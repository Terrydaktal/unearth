from __future__ import annotations

import re
import os
import tempfile
import unittest
from pathlib import Path

try:
    from .harness import Fixture, osc8_links, output_lines, run_tool, strip_terminal_controls
except ImportError:  # unittest discover -s tests/output_contract
    from harness import Fixture, osc8_links, output_lines, run_tool, strip_terminal_controls  # type: ignore


class UnearthOutputContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixture = Fixture()
        self.fixture.populate()

    def tearDown(self) -> None:
        self.fixture.close()

    def result_paths(self, result) -> set[str]:
        return {
            line.strip()
            for line in output_lines(result)
            if line.strip() and not re.match(r"^\s*\d+\s+", line)
        }

    def test_plain_search_is_an_independent_recursive_result_set(self) -> None:
        result = run_tool("unearth", ["--color=never", "a", self.fixture.src])
        self.assertEqual(result.returncode, 0, result.plain)
        paths = self.result_paths(result)
        expected = {
            str(self.fixture.src / "a.txt"),
            str(self.fixture.src / "sub" / "a-hardlink.txt"),
            str(self.fixture.src / "leading-dash"),
            str(self.fixture.src / "dangling"),
            str(self.fixture.src / "space name.txt"),
        }
        self.assertEqual(paths, expected, result.plain)
        self.assertNotIn(str(self.fixture.src / ".hidden"), paths)

    def test_live_projections_agree_on_relative_ignores_aliases_and_cycles(self) -> None:
        root = self.fixture.root / "project"
        (root / "deep").mkdir(parents=True)
        (root / ".gitignore").write_text("/skip-needle\n")
        for leaf in ("skip-needle", ".hidden-needle", "deep/needle"):
            (root / leaf).write_text("payload")
        (root / "alias").symlink_to("deep")
        (root / "deep" / "cycle").symlink_to("..")
        for threads in ("1", "4"):
            for extra in ([], ["--sort", "name", "asc"]):
                for follow in (False, True):
                    expected = [str(root / "deep/needle")]
                    options = ["--live", "--ignore", "--color=never", "--threads", threads, *extra]
                    if follow:
                        expected.append(str(root / "alias/needle"))
                        options.append("--follow-links")
                    with self.subTest(options=options):
                        result = run_tool("unearth", [*options, "needle", "./project"],
                                          cwd=self.fixture.root, timeout=5)
                        self.assertEqual(result.returncode, 0, result.plain)
                        self.assertCountEqual(result.stdout.splitlines(), expected)
                        relative = run_tool("unearth", [*options, "--path", "project", "needle"],
                                            cwd=self.fixture.root, timeout=5)
                        self.assertEqual(relative.returncode, 0, relative.plain)
                        self.assertCountEqual(relative.stdout.splitlines(),
                                              [os.path.relpath(p, self.fixture.root) for p in expected])

    def test_streamed_styles_match_buffered_rendering_and_limits(self) -> None:
        for style in (["--color=always"], ["--color=never", "--classify"],
                      ["--color=always", "--classify", "--hyperlink", "--highlight-match"]):
            with self.subTest(style=style):
                args = ["--live", *style, "a", self.fixture.src]
                streamed = run_tool("unearth", args)
                buffered = run_tool("unearth", ["--sort", "name", "asc", *args])
                self.assertEqual(streamed.returncode, 0, streamed.plain)
                self.assertEqual(buffered.returncode, 0, buffered.plain)
                self.assertEqual(sorted(streamed.stdout.splitlines()), sorted(buffered.stdout.splitlines()))
                zero = run_tool("unearth", ["--limit", "0", *args])
                self.assertEqual(zero.returncode, 2, zero.plain)
                for limit in (1, 2):
                    limited = run_tool("unearth", ["--limit", str(limit), *args])
                    self.assertEqual(limited.returncode, 0, limited.plain)
                    self.assertEqual(len(limited.stdout.splitlines()), limit)
                    self.assertNotIn("timed out", limited.stderr)

    def test_raw_names_are_native_and_failed_publication_preserves_previous_pair(self):
        with tempfile.TemporaryDirectory(prefix="fzf-history-unearthtest_", dir="/tmp") as tmp:
            cache = Path(tmp)
            env = {"USER": cache.name.removeprefix("fzf-history-"), "FISH_PID": "4242"}
            (self.fixture.src / os.fsdecode(b"raw-\xff")).touch()
            args = ["--live", "--cache-raw", "--limit", "1", "raw-", self.fixture.src]
            self.assertEqual(run_tool("unearth", args, env=env).returncode,0)
            paths = [cache / f"universal-last-{kind}-4242" for kind in ("dirs","files")]
            previous = [path.read_bytes() for path in paths]
            self.assertIn(b"raw-\xff\n",previous[1])
            (self.fixture.src / "raw-\nline").touch()
            for options in [[], ["--sort","name","asc"],["-F"]]:
                result = run_tool("unearth", [*options,*args],env=env)
                self.assertNotEqual(result.returncode,0)
                self.assertIn("raw path cache",result.stderr)
                self.assertEqual(previous,[path.read_bytes() for path in paths])

    def test_streamed_raw_cache_keeps_all_matches_when_display_is_limited(self) -> None:
        args = ["--live", "--cache-raw", "--color=always", "--limit", "1", "a", self.fixture.src]
        # Raw path histories have a fixed /tmp parent; use an exclusively created
        # private user namespace rather than touching any real user's history.
        with tempfile.TemporaryDirectory(prefix="fzf-history-unearthtest_", dir="/tmp") as private:
            cache = Path(private)
            env = {"USER": cache.name.removeprefix("fzf-history-"), "FISH_PID": "4242"}
            paths = [cache / f"universal-last-{kind}-4242" for kind in ("dirs", "files")]
            buffered = run_tool("unearth", ["--sort", "name", "asc", *args], env=env)
            self.assertEqual(buffered.returncode, 0, buffered.plain)
            expected = [set(path.read_bytes().splitlines()) for path in paths]
            self.assertGreater(len(expected[1]), 1)
            streamed = run_tool("unearth", args, env=env)
            self.assertEqual(streamed.returncode, 0, streamed.plain)
            self.assertEqual(len(streamed.stdout.splitlines()), 1)
            self.assertEqual([set(path.read_bytes().splitlines()) for path in paths], expected)

    def test_name_sort_preserves_special_file_classifiers(self) -> None:
        pipe = self.fixture.src / "perf-pipe"
        os.mkfifo(pipe)
        result = run_tool("unearth", ["--live", "--classify", "--color=never", "--sort", "name", "asc", "perf-pipe", self.fixture.src])
        self.assertEqual(result.returncode, 0, result.plain)
        self.assertEqual(result.stdout.strip(), str(pipe) + "|")

    def test_full_regex_and_type_filters_are_composable(self) -> None:
        full = run_tool(
            "unearth",
            ["--full", "--color=never", "txt", self.fixture.src],
        )
        self.assertEqual(full.returncode, 0, full.plain)
        self.assertIn("a.txt", full.plain)

        regex = run_tool(
            "unearth",
            ["--regex", "--color=never", r"^a", self.fixture.src],
        )
        self.assertEqual(regex.returncode, 0, regex.plain)
        self.assertIn("a.txt", regex.plain)
        self.assertNotIn("b.txt", regex.plain)

        files = run_tool(
            "unearth",
            ["--file", "--color=never", "link", self.fixture.src],
        )
        self.assertEqual(files.returncode, 0, files.plain)
        self.assertIn("link", files.plain)
        dirs = run_tool(
            "unearth",
            ["--dir", "--color=never", "sub", self.fixture.src],
        )
        self.assertEqual(dirs.returncode, 0, dirs.plain)
        self.assertIn("sub/", dirs.plain)

    def test_recurse_hidden_and_limit_boundaries(self) -> None:
        no_recurse = run_tool(
            "unearth",
            ["--no-recurse", "--color=never", "b", self.fixture.src],
        )
        self.assertEqual(no_recurse.returncode, 0, no_recurse.plain)
        self.assertNotIn("b.txt", no_recurse.plain)

        hidden = run_tool(
            "unearth",
            ["--hidden", "--color=never", "hidden", self.fixture.src],
        )
        self.assertEqual(hidden.returncode, 0, hidden.plain)
        self.assertIn(".hidden", hidden.plain)

        limited = run_tool(
            "unearth",
            ["--limit", "1", "--color=never", "a", self.fixture.src],
        )
        self.assertEqual(limited.returncode, 0, limited.plain)
        listed = [line for line in output_lines(limited) if str(self.fixture.src) in line]
        self.assertLessEqual(len(listed), 1)

    def test_counts_and_sizes_have_machine_parseable_columns(self) -> None:
        counts = run_tool(
            "unearth",
            ["--counts", "--color=never", "a", self.fixture.src],
        )
        self.assertEqual(counts.returncode, 0, counts.plain)
        self.assertRegex(counts.plain, r"\b\d+\s+.*src")

        sizes = run_tool(
            "unearth",
            ["--sizes", "--color=never", "a", self.fixture.src],
        )
        self.assertEqual(sizes.returncode, 0, sizes.plain)
        for line in output_lines(sizes):
            self.assertRegex(line, r"^[0-9.]+[A-Za-z-]+\t")

    def test_sort_limit_and_reverse_are_deterministic(self) -> None:
        normal = run_tool(
            "unearth",
            ["--sort", "name", "asc", "--color=never", "a", self.fixture.src],
        )
        repeated = run_tool(
            "unearth",
            ["--sort", "name", "asc", "--color=never", "a", self.fixture.src],
        )
        reverse = run_tool(
            "unearth",
            ["--sort", "name", "asc", "--reverse", "--color=never", "a", self.fixture.src],
        )
        self.assertEqual(normal.returncode, 0, normal.plain)
        self.assertEqual(normal.plain, repeated.plain)
        self.assertEqual(reverse.returncode, 0, reverse.plain)
        self.assertNotEqual(normal.plain, reverse.plain)

    def test_hyperlinks_preserve_pcmanfm_parent_selection_target(self) -> None:
        result = run_tool(
            "unearth",
            ["--hyperlink", "--color=never", "a.txt", self.fixture.src],
        )
        self.assertEqual(result.returncode, 0, strip_terminal_controls(result.combined))
        links = osc8_links(result.combined)
        self.assertGreaterEqual(len(links), 2, repr(result.combined))
        self.assertTrue(any("?select=" in uri for uri, _label in links))
        self.assertTrue(any(uri.endswith("/a.txt") for uri, _label in links))

    def test_highlighting_is_an_escape_only_presentation_change(self) -> None:
        plain = run_tool("unearth", ["--color=never", "a.txt", self.fixture.src])
        highlighted = run_tool(
            "unearth",
            ["--highlight-match", "--color=always", "a.txt", self.fixture.src],
        )
        self.assertEqual(plain.returncode, 0, plain.plain)
        self.assertEqual(highlighted.returncode, 0, highlighted.plain)
        self.assertEqual(strip_terminal_controls(plain.combined), strip_terminal_controls(highlighted.combined))
        self.assertIn("\x1b[", highlighted.combined)

    def test_invalid_root_has_nonzero_status_and_diagnostic(self) -> None:
        result = run_tool(
            "unearth",
            ["--color=never", "needle", self.fixture.root / "missing"],
        )
        # Explicit unreadable/missing roots fail closed: they must not silently
        # look like a complete empty search or fall back to a global scan.
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("results are incomplete", result.plain)

    def test_empty_and_missing_nested_roots_finish_without_global_fallback(self) -> None:
        empty = self.fixture.root / "empty-shutdown"
        empty.mkdir()
        missing = self.fixture.root / "missing-shutdown" / "nested"
        styles = (
            ["--color=never"],
            ["--color=always", "--classify"],
            ["--color=never", "--sort", "name", "asc"],
        )
        # A long application deadline distinguishes prompt root failure from a
        # global fallback that only exits when its timer eventually expires.
        for attempt in range(8):
            for style in styles:
                for root in (empty, missing):
                    with self.subTest(attempt=attempt, style=style, root=root.name):
                        result = run_tool(
                            "unearth", ["--live", "--timeout", "30", *style, "needle", root],
                            cwd=self.fixture.root, timeout=3,
                        )
                        self.assertEqual(result.stdout, "")
                        if root == empty:
                            self.assertEqual(result.returncode, 0, result.plain)
                            self.assertEqual(result.stderr, "")
                        else:
                            self.assertEqual(result.returncode, 1, result.plain)
                            self.assertIn("results are incomplete", result.stderr)
                            self.assertNotIn("timed out", result.stderr)

    def test_expired_live_deadline_closes_streamed_and_buffered_searches(self) -> None:
        for attempt in range(8):
            for style in (["--color=never"], ["--color=always", "--classify"],
                          ["--color=never", "--sort", "name", "asc"]):
                with self.subTest(attempt=attempt, style=style):
                    result = run_tool(
                        "unearth", ["--live", "--timeout", "0", *style, "*", self.fixture.src],
                        cwd=self.fixture.root, timeout=3,
                    )
                    self.assertEqual(result.returncode, 1, result.plain)
                    self.assertEqual(result.stdout, "")
                    self.assertIn("search timed out; results are incomplete", result.stderr)

    def test_contains_all_and_path_scope_do_not_confuse_words_with_roots(self) -> None:
        result = run_tool(
            "unearth",
            ["--contains-all", "a", "hardlink", "--color=never", "--path", str(self.fixture.src)],
        )
        self.assertEqual(result.returncode, 0, result.plain)
        self.assertIn("a-hardlink.txt", result.plain)
        self.assertNotIn("b.txt", result.plain)



if __name__ == "__main__":
    unittest.main()
