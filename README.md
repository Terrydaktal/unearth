# unearth - Parallel Recursive File Searcher

`unearth` is implemented in Rust.

Build:

```bash
cargo build --locked --release --bin unearth
cargo build --locked --release --features watcher --bin fsxd --bin unearthd
cargo build --locked --release --no-default-features --bin unearth --target-dir target/live-only
```

The default release build produces the indexed short-lived `unearth` client without watcher-only
code. The `index` feature is optional; `--no-default-features` produces a genuinely SQLite-free
live client. The short-lived client uses the system allocator by default.
Use `--features jemalloc` to opt in; the `watcher` feature still enables it automatically.
Build `fsxd` with the `watcher` feature when installing the live index service.
`unearthd` remains a compatibility entry point. Cargo fetches the shared
[fsx-core](https://github.com/Terrydaktal/fsx-core) library at its pinned
revision, along with the Linux/Android
[fsx-dir](https://github.com/Terrydaktal/find2fd/tree/main/rust/fsx-dir) directory reader
at its pinned Git revision. No installed find2fd executable is required.

Build from a full, writable Git clone (not a shallow clone or a source ZIP)
with Git and Python 3.11+ on the build host. No Python or Git is needed to
run the binaries. The tracked `APP-VERSION` epoch and this repository's
reachable commit count determine the version prefix. Each actual Cargo build
script run reserves a counter for that commit and component in ignored
`.app-version/`; no-op builds reuse the embedded stamp. Fresh checkouts
start their own counters. The Cargo manifest's dependency version is separate.
Build all three together with `cargo build --locked --release --features watcher --bins`
to give them the same stamp. `--version` and the ELF record name the executable;
`--build-info` additionally includes the application SHA and dirty state
(`unearthd` retains the compatibility package name `unearth`).

## Source structure

`src/app.rs` is the small composition root. The responsibility boundaries are:

- `src/app/model.rs`: shared data types and time conversion helpers.
- `src/app/cli.rs` and `cli/`: argument parsing, help text, and binary entry-point dispatch.
- `src/app/patterns.rs`: wildcard, regex, quote, and implicit-path parsing.
- `src/app/filesystem.rs`: live match policy, directory scheduling and worker limits.
- `src/app/aggregate.rs`: overlapping directory totals and routing between checked NTFS and live scans.
- `src/app/presentation.rs` and `presentation/`: sizes, sorting, colors, hyperlinks, highlighting, and output transforms.
- `src/app/search.rs`: live filesystem search orchestration.
- `src/app/streaming.rs`: first-result publication and bounded-latency batched output.
- `src/app/index/storage.rs` and `storage/`: database connections, schema, manifests and diagnostics.
- `src/app/index/refresh.rs` and `refresh/`: transactions, discovery, fingerprints, diffs, sidecars, path rules and purges.
- `src/app/index/query.rs` and `query/`: indexed searches, recursive totals and a common local/socket recent-row iterator.
- `src/app/index/protocol.rs` and `protocol/`: the private `fsxd` Unix-socket protocol.
- `src/app/index/snapshot.rs`: the legacy per-query snapshot cache compatibility layer.
- `src/app/watcher.rs` and `watcher/`: coordination, backend events, ownership, queues, mutations and metrics.
- `src/app/index/query_lock.rs`: advisory locks for refresh workers and query servers. A `.lock` file may remain when idle; its presence alone never indicates a busy worker.
- `tests/live_watcher.sh`: temporary-tree integration and event-flood test for live updates.
- `tests/live_no_index.sh`: verifies the SQLite-free release client searches a
  private tree without creating cache files or accepting index requests.
- `tests/artifact_identity.py target/release`: checks each built executable's
  JSON identity against this repository's HEAD and package version.
- `tests/help_matrix.sh`: exercises command behavior, including global directory
  discovery; run this matrix in a disposable filesystem namespace or VM.

The default client does not compile the watcher subsystem. `fsxd` is built with the
`watcher` feature and owns the shared fsx live index.

Unearth consumes the shared `fsx` crate for terminal escaping, file-URI encoding, compact size
formatting, canonical lexical directory keys, storage detection, traversal primitives,
aggregate accounting, owner validation and private locks. Unearth retains search policy, LS_COLORS
precedence, SQLite schema, snapshot formats, and watcher state-machine behavior locally.

Filesystem paths stored in SQLite use fsx's lossless UTF-8 representation: literal percent signs
are escaped as `%25` and invalid Unix bytes are encoded as `%XX`. The representation preserves
directory separators and round-trips to the original `PathBuf`, so non-UTF-8 names remain
searchable and usable by the watcher. `--index-binary` decodes those keys and writes a
length-prefixed record containing the original path bytes rather than the escaped database text.

All path-bearing command-line operands, maintenance roots, watcher roots, and `--watch-metrics`
outputs retain their `OsString` form through argument parsing. UTF-8 conversion is limited to
flags, regex terms, SQL text, and human-readable diagnostics.

## Streaming output

Unsorted single-pattern live searches, including `f`'s full-path, coloured,
classified and hyperlinked output, publish the first match immediately. Later
matches are batched on a 50 ms cadence in both the walker and output consumer;
pending output is flushed even if the walker finds no further matches. An idle
consumer with no pending output blocks normally, without a timer thread or
periodic polling. Daemon queries flush before waiting for another complete
response frame, while keeping already-buffered bursts batched.

These intervals bound application buffering, not time spent inside a blocking
filesystem call, SQLite step, or slow terminal write. Global sorting, reversal,
aggregate counts and aligned long output retain their existing collection and
ordering behavior; `ff`'s date-sorted display is unchanged.

## Indexed fast-start snapshots

The shared fsx index and its per-root fast-start snapshots live under
`$XDG_CACHE_HOME/fsx/index` or `~/.cache/fsx/index`. The main database is
`fsx.db`; each snapshot uses
a stable FNV-1a hash of its canonical root and has a `.snapshot` suffix; the
canonical root is also embedded in the header and validated by consumers.

The versioned binary file contains the canonical root, exact counts for all
entries/files/directories, and `(kind, byte length, path)` records. The header
and first records can be read without scanning the large SQLite database, while
the remaining records are suitable for sequential background ingestion. A
sorted `.manifest` sidecar stores each current path with its pooled directory and
name IDs. Unearth memory-maps that file for incremental comparison instead of
materializing the same paths from SQLite.

`--index-refresh DIR` first performs a parallel path/kind scan and compares its
stable order-independent fingerprint with the last committed refresh. Unchanged
roots skip all SQLite and snapshot reconstruction. For a small change set, the
sorted scan is merge-diffed with the memory-mapped manifest so only removed and
added database entries are written. Unearth atomically replaces the manifest and
writes a cumulative `.delta` containing snapshot additions and tombstones; the
large base snapshot is not rewritten. A change set remains incremental while it
is at most 20% of the larger entry count, with a floor of 1,024 and a ceiling of
100,000 changes. A cumulative delta is compacted after 50,000 records. Larger
changes preserve pooled IDs, assign new IDs in memory, and insert compact entry
records in 1,000-row SQL batches as a full root reconstruction, then atomically
replace the base snapshot and manifest. Missing, stale, or malformed sidecars are
self-healed from the committed database. `--index-snapshot DIR` performs
only the snapshot-build portion for an existing index, which is useful when
upgrading. `--index-purge DIR` removes the associated snapshots. Consumers such
as Friz may use the snapshot for startup and fall back to `fsx.db` when it is
absent, incompatible, or does not cover the requested filtering mode.

## Live index

The live index uses the same pooled SQLite database; it does not create a second database or a
Friz-specific cache. Start it in the foreground with one or more roots:

```bash
fsxd /home /media
```

`fsxd` is the dedicated long-running index owner. It stays in the foreground and should be
run under a supervisor such as the user service in `systemd/fsxd.service`. The compatibility
`unearthd` binary and legacy `unearth --watch ...` form remain accepted.

The schema maintains direct allocated-size and file/directory counts per pooled
directory with SQLite entry triggers. It stores device and inode identity even
for single-link files, so an event creating a second name can find the first.
Shared fsx consumers can therefore
aggregate directory rows instead of every entry and still reproduce live
hardlink-deduplication semantics. Schema upgrades backfill direct statistics
once; fsxd populates inode completeness during its next initial refresh.

When a clean watcher covers the requested root, `--full` searches automatically query the daemon's
Unix socket. If no daemon covers the root, Unearth falls back to its normal filesystem scan.

For indexed searches that request recursive directory sizes (`--sizes` or `-L`), Unearth aggregates
the stored regular-file sizes directly in SQLite while the watcher is clean. If the watcher is
dirty, absent, or any regular-file size in a requested subtree is missing, that subtree uses the
existing live filesystem walker instead, preserving size correctness during refreshes and partial
indexes.

Unearth starts the event backend before the initial scan so changes made during that scan are not
lost. It prefers fanotify file-handle events when the kernel permits filesystem marks. Without the
required permission or filesystem support it falls back to recursive inotify. Inotify needs one
watch per directory, so very large trees may require a higher `fs.inotify.max_user_watches` value;
fanotify avoids that per-directory watch cost.

For known hardlinks with names outside the watched root, size queries check
one representative per affected inode and fall back to a live walk if its
metadata changed. Inotify cannot tell a directory that a new link to one of
its files appeared elsewhere. To catch those changes without rescanning every
file on each listing, fsxd also watches up to 8,192 file names or 1/64 of
`fs.inotify.max_user_watches`, whichever is smaller. Directory watches take
priority and can reclaim the whole extra budget.

If a previously single-link file has no such watch, creating and writing
through a new link **outside** the watched tree can leave its indexed size
stale until another event or reconciliation. Use `unearth --live --sizes '*'`
when this matters, or point Tree/Twig at a nonexistent database for a live
listing (for example, `FSX_INDEX_DB=/dev/null/unused twig -laS`). A large
tree does not, by itself, disable indexed listings.

The privileged fanotify path requires the kernel capabilities needed for filesystem marks and
`open_by_handle_at` (`CAP_SYS_ADMIN` and, on kernels that enforce it, `CAP_DAC_READ_SEARCH`). A
normal user invocation therefore uses inotify and keeps the SQLite database owned by that user;
running the whole command as root is not required for the fallback and can make the cache
inaccessible to later user queries.

Events are coalesced into short SQLite transactions. Current entries retain modification time,
size, activity time, event kind, and the latest actor metadata. Actor classification is deliberately
conservative: fanotify can identify the executable and UID/PID when available; inotify records the
actor as unknown because ordinary inotify events do not carry a process identity. Overflow,
unmount, unresolved file handles, renames of whole directories, and new mount points trigger a
reconciliation scan. A removed drive is not deleted from the pooled database; its rows remain
available until the mount is reattached and reconciled or the root is purged.

The watcher is event-driven by default and does not perform unconditional periodic scans. Queue
overflow, unmounts, unresolved file handles, directory moves, and new mount points still trigger
targeted reconciliation. Set `UNEARTH_WATCH_RECONCILE_SECS` to a positive number of seconds to
enable an additional periodic safety scan, or set it to `0` to explicitly disable that optional
scan. A full initial scan is still performed when the watcher starts.

Inspect persisted state with:

```bash
unearth --watch-status
```

For automation, use the bounded read-only JSON snapshot. It never repairs stale rows and returns
`available=false` instead of waiting indefinitely for a locked writer:

```bash
unearth --watch-status-json
```

For a stalled Linux watcher, `tools/build/capture-fsxd.sh PID NEW_OUTPUT_DIR`
captures process status, limits, command line and any available stack/debugger
or coredump metadata. Choose the PID of the intended watcher and a new directory
under an existing private parent. Attaching a debugger can briefly pause it;
captures can contain private paths and values. No elevation is attempted.

The release CLI contracts live in `tests/output_contract/`. After a release
build, run `python3 -m unittest discover -v -s tests/output_contract`.
Set `UNEARTH_BIN` to select a specific artifact. For SQLite-free builds,
run `python3 -m unittest discover -s tests/output_contract -p 'test_unearth*.py'`
and repeat with `-p 'test_plain_live.py'`. The indexed suite also checks
index record framing and fallback when a watcher becomes dirty mid-query.
Linux, Python, a C compiler, and PTYs are needed for the streaming/deadline
fixtures; binutils is used by `tests/artifact_identity.py` for ELF inspection.

Collect one-second resource samples for a watcher with:

```bash
fsxd --watch-metrics "$HOME/.cache/fsx/home-metrics.tsv" --watch-metrics-ttl 300 "$HOME"
```

The TSV contains current RSS and virtual memory, cumulative user/system CPU time, interval CPU
percentage, thread count, event counters, and scan/database timings. It is truncated when the
watcher starts and flushed after every sample, so it can be inspected while the watcher runs.
Collection stops automatically at the requested TTL or 16 MiB (the default byte cap). Set
`FSX_DIAGNOSTICS=off` to disable optional metrics globally for a run.

Run the repeatable live-watcher integration test against a temporary tree:

```bash
tests/live_watcher.sh
UNEARTH_LIVE_STRESS_COUNT=100000 UNEARTH_LIVE_OVERFLOW_COUNT=50000 tests/live_watcher.sh
UNEARTH_LIVE_CANCEL_COUNT=20000 tests/live_watcher.sh
```

The test verifies initial indexing, newly-created directory trees, rename and recursive removal,
the selected fanotify/inotify backend, and metrics output. If `UNEARTH_LIVE_OVERFLOW_COUNT` is
larger than the kernel inotify queue, it pauses the daemon while flooding a pre-watched directory
and verifies recorded overflow recovery. `UNEARTH_LIVE_CANCEL_COUNT` creates a large startup tree,
terminates the daemon during startup, and verifies that it exits cleanly. An unprivileged run
normally exercises the inotify fallback; fanotify selection requires the permissions available to
the daemon. Mounted drive add/remove testing should be performed separately on a disposable test
mount because it requires mount privileges and the watcher polls mount coverage rather than creating
mounts itself.

For a compact summary of a completed report:

```bash
awk -F '\t' 'NR==1 {for (i=1;i<=NF;i++) c[$i]=i; next} {n++; r=$(c["rss_bytes"]); p=$(c["cpu_percent"]); rs+=r; ps+=p; if (r>rp) rp=r; if (p>pp) pp=p; ms=$(c["elapsed_ms"]); raw=$(c["raw_events"]); b=$(c["batches"])} END {printf "samples=%d duration=%.1fs avg-rss=%.2fMiB peak-rss=%.2fMiB avg-cpu=%.3f%% peak-cpu=%.3f%% raw-events=%d batches=%d\n", n, ms/1000, rs/n/1048576, rp/1048576, ps/n, pp, raw, b}' "$HOME/.cache/unearth/home-metrics.tsv"
```

Live event updates write the pooled database directly and do not delete or rebuild binary sidecars
for every event. Indexed queries read the current pooled database immediately; an explicit refresh
or sidecar rebuild can publish a matching snapshot atomically.

Run from this repo:

```bash
target/release/unearth --help
target/release/fsxd --help
target/release/unearthd --help
target/release/fsxd --build-info
```

Install to your PATH:

```bash
ln -sfn "$PWD/target/release/unearth" ~/.local/bin/unearth
ln -sfn "$PWD/target/release/fsxd" ~/.local/bin/fsxd
ln -sfn "$PWD/target/release/unearthd" ~/.local/bin/unearthd
```

Install the optional user service to start the home watcher with the user session:

```bash
mkdir -p ~/.config/systemd/user
ln -sfn "$PWD/systemd/fsxd.service" ~/.config/systemd/user/fsxd.service
ln -sfn "$PWD/systemd/unearthd.service" ~/.config/systemd/user/unearthd.service
systemctl --user daemon-reload
systemctl --user enable --now fsxd.service
```

The service can be inspected with `systemctl --user status fsxd` and the indexed state can be
queried independently with `unearth --watch-status`.

```
A parallel recursive file searcher

Usage:
  unearth <filename/dirname> [<search_dir>]
  unearth (--full|-F) <pattern1>  [<pattern2> <pattern3>...]
                       [--dir|-d] [--file|-f] [--regex|-r] [--bypass|-b]
                       [--classify|-C]
                       [--absolute-paths|-A]
                       [--counts]
                       [--long|-l] [--long-true-dirsize|-L]
                       [--sizes]
                       [--contains-all]
                       [--highlight-match|--match-red]
                       [--path DIR]
                       [--timeout N] [--sort date|size|name asc|desc] [--limit N]
                       [--reverse]
                       [--no-recurse|-R] [--follow-links]
                       [--ignore] [--hidden|-H] [--threads N]
                       [--cache-raw] [--snapshot-cache] [--live|--no-index]
                       [--index|--index-if-watched] [--index-binary]
                       [--recent N]
                       [--index-refresh DIR] [--index-snapshot DIR]
                       [--index-purge DIR]
                       [--watch ROOT ...] [--watch-status] [--watch-metrics FILE]
                       [--color=auto|always|never] [--hyperlink]
  unearth (--version|-V)

Arguments:
   <filename/dirname>:
      The file or directory name to search for. Supports exact and partial
      matching by default; use --regex/-r for regex matching.

   SEARCH MATRIX:

   Goal           | Shorthand      | Wildcard Format | Regex Format
   ---------------|----------------|-----------------|------------------
   Contains (All) | abc            | "*abc*"         | -r "abc"
   Contains (File)| abc -f         | "*abc*" -f      | -r "abc" -f
   Contains (Dir) | abc -d         | "*abc*" -d      | -r "abc" -d
   Exact (All)    | -              | -               | -r "^abc$"
   Exact (File)   | -              | -               | -r "^abc$" -f
   Exact (Dir)    | /abc/          | -               | -r "^abc$" -d
   Starts (All)   | /abc           | "abc*"          | -r "^abc"
   Starts (File)  | /abc -f        | "abc*" -f       | -r "^abc" -f
   Starts (Dir)   | /abc -d        | "abc*" -d       | -r "^abc" -d
   Ends (All)     | -              | "*abc"          | -r "abc$"
   Ends (File)    | -              | "*abc" -f       | -r "abc$" -f
   Ends (Dir)     | abc/           | "*abc" -d       | -r "abc$" -d

   <search_dir>:
      Location to search. Defaults to '.' (the current directory).
      Behavior follows this priority:
      1. Local/Absolute Path: If the path exists on disk (e.g., '.', '/',
      or a specific path), the search is limited to that directory and
      will not fallback to a global search.
      2. Global Pattern Match: If the path does not exist, the script
      searches the ENTIRE disk for all directories matching the pattern
      (see matrix below) and searches inside them.

   SEARCH DIR MATRIX:

   Goal           | Shorthand | Wildcard Format | Regex Format
   ---------------|-----------|-----------------|------------------
   Contains       | abc       | "*abc*"         | -r "abc"
   Exact          | /abc/     | -               | -r "^abc$"
   Starts         | /abc      | "abc*"          | -r "^abc"
   Ends           | abc/      | "*abc"          | -r "abc$"

   With --full, one plain term still matches the basename. Path patterns
   containing / and regex patterns also check the path. Multiple terms
   must all match the path and at least one must match the basename.
   Use --contains-all to allow all terms to match in ancestors.

   Example: unearth --full "src" "main"   # Matches src/main.rs
   Example: unearth --full "test"         # Returns /path/to/test, but hides
   /path/to/test/file

Notes:
  - Use quotes around patterns containing $ or * to prevent shell expansion.
  - Regex mode is only enabled with --regex/-r.
  - Name contains-all mode is implicit when 2+ plain positional terms are
    provided (legacy name+search_dir selector forms still use search_dir mode),
    or enabled with --contains-all:
    `unearth WORD1 WORD2 [WORD3 ...] [PATH]`
    It finds filenames/paths containing all words in any order.
    PATH is implicit only if last arg is absolute (`/x`), explicit relative
    (`./x`, `../x`, `~/x`), or contains a slash (`a/b`).
    A bare token like `folder1` is treated as a search term unless
    `--path folder1` is used.
  - Plain patterns are contains. For exact matches use regex anchors
    (e.g., --regex "^word$"), or /word/ for exact-directory shorthand.

Options:
  --dir, -d
      Limit results to directories.
  --file, -f
      Limit results to files.
  --counts
      Show a summary of matches by parent folder (folder path + count), instead
      of listing every matching file. If a directory itself matches, it counts
      as 1 match for its parent folder. Note: --long does not change --counts
      output.
  --full, -F
      Enable path matching as described above. A single plain name
      remains a basename search; --recent uses the full path.
  --classify, -C
      Force classifier decorators in output (`/`, `@`, `|`, `=`, `*`) even
      when stdout is not a TTY.
  --absolute-paths, -A
      Print absolute paths in output (display only). Does not change matching
      behavior.
  --highlight-match, --match-red
      Show matched text in red inside output paths.
  --regex, -r
      Treat filename/dirname and search_dir patterns as regular expressions.
  --long, -l
      Show the activity date and size (B, KiB, MiB, GiB, TiB) at the start of
      each line. Dates share Twig's ls-style layout and dim colour: recent
      entries use D Mon HH:MM and older entries use D Mon  YYYY.
  --color=auto|always|never
      Sizes blend from green through yellow (1 GiB) to dark red (500 GiB).
      Sizes of 500 GiB or more are bold.
      A nonempty NO_COLOR disables automatic colour.
  --sizes
      Show compact sizes for matching files and recursively computed sizes
      for matching directories as: SIZE<TAB>PATH.
      Units are B/K/M/G/T, capped to 6 characters including the unit
      (for example 1.111M, 111.1M).
      For top-level system trees under `/` (`/mnt`, `/media`, `/dev`,
      `/proc`, `/sys`, `/run`), size is shown as `-` to avoid expensive
      recursive traversal.
      Recursive directory totals prefer an NTFS MFT fast path on ntfs/ntfs3/
      fuseblk for disjoint requests. Overlapping requests and unavailable or
      incomplete MFT reads use the shared live scanner.
      Set UNEARTH_NTFS_DEBUG=1 to print fast-path status.
      Symlinked directories are not traversed.
  --contains-all
      Force name contains-all mode even with fewer than 3 positional words.
      Positional args are treated as required name/path terms, with an optional
      trailing PATH (implicit only for `/x`, `./x`, `../x`, `~/x`, or `a/b`).
  --path DIR
      Set a literal search root for contains-all name matching mode.
      This allows bare relative directories like `folder1` to be treated as
      path roots instead of search terms.
  -L, --long-true-dirsize
      Extended long output for directories:
      DATE REALDIRSIZE FILECOUNT PATH
      Symlinked directories are not traversed (shown as link size, count 0).
  --sort FIELD ORDER
      Sort listed results by metadata. Supported:
      --sort date asc|desc, --sort size asc|desc, --sort name asc|desc
      For directories, size sort uses real allocated directory size.
      With --no-recurse/-R, size sort uses direct entry size for speed.
      Note: --counts output is always sorted ascending by count, then folder,
      and ignores --sort.
  --limit N
      Return at most N listed results. With --sort, unearth selects only the
      best N entries and sorts that subset. --counts ignores this option.
      Example: unearth "*" ~ --sort date desc --limit 10
  --reverse
      Reverse the final result order. With --limit, the limit is selected
      before the selected results are reversed.
  --hyperlink
      Emit split file:// hyperlinks. The parent-directory link includes
      ?select= so PCManFM can preselect the matching file or directory.
  --no-recurse, -R
      Search only the immediate entries in each search root (no recursion).
  --follow-links
      Follow symlinked directories while searching.
  --ignore
      Respect ignore rules (.gitignore/.ignore/.fdignore). By default, unearth
      bypasses ignore rules.
  --visible-only
      Exclude hidden files/directories (dotfiles). By default, unearth includes
      hidden entries.
  --threads N
      Override scan workers for live searches and index maintenance.
      Use a positive integer. Live scans default to one worker on HDDs,
      up to eight on SSDs and up to twelve on NVMe. Unknown removable
      storage under /media and Android shared storage retain the serial
      fallback. Index maintenance uses up to eight workers by default
      (up to sixteen for recent queries).
  --cache-raw
      Save matched directories to:
      /tmp/fzf-history-$USER/universal-last-dirs-<fish pid>
      and files to:
      /tmp/fzf-history-$USER/universal-last-files-<fish pid>
      For every match, also save its parent directory to the dirs file.
  --snapshot-cache
      Print the last complete cached snapshot for this exact command
      immediately, then refresh that snapshot in the background.
      Timed-out scans do not replace an existing snapshot. Background
      snapshot refreshes retain a 24-hour safety timeout unless --timeout is
      passed explicitly; foreground searches have no deadline by default.
  --live, --no-index
      Force a live filesystem traversal. This never reads, opens, creates, or
      refreshes the SQLite index, including for --full/-F searches. It cannot
      be combined with index, watcher, recent, or snapshot modes.
  --index
      Query the global pooled path database instead of walking the filesystem.
      The database is stored at ~/.cache/fsx/index/fsx.db unless
      XDG_CACHE_HOME is set. Current DB rows are returned immediately; if the
      root is missing or stale, one background refresh is started. Plain terms
      of three or more characters use trigram indexes over pooled names and
      directory paths. Existing databases build these indexes once on the first
      indexed query after upgrading, which increases that same database's size.
  --watch ROOT ...
      Compatibility alias for the separate fsxd daemon. Perform an initial
      scan and continuously update the pooled database from fanotify filesystem
      or recursive inotify events.
  --watch-status
      Print persisted watcher backend, state, generation, and recovery status.
  --watch-metrics FILE
      Sample the live watcher once per second and write a TSV report containing
      RSS/virtual memory, user/system CPU time, CPU percentage, thread count,
      event throughput, and refresh/database timings. This is valid only with
      --watch; the file is truncated when the watcher starts.
  --index-if-watched
      Query the pooled database when a clean live watcher covers the requested
      root; otherwise use the normal filesystem scan.
  --recent N
      Query the indexed database for the N most recently created-or-modified
      entries under DIR, ordered newest first. If DIR is omitted, '.' is used.
      This uses the same unearth index as --index and synchronously refreshes the
      covering indexed root unless a clean --watch owner covers it, so results
      never come from an intentionally stale snapshot. Files, directories, and symlinks are included by default; use
      -f or -d to restrict the type. Add --long/-l to show the activity
      date and size beside each path. Terms before DIR filter the results;
      --full/-F matches those terms against the complete path. Filtering is
      performed in SQL before matching rows are rendered.
  --index-refresh DIR
      Rebuild indexed rows for DIR in the global database. Directory paths and
      repeated entry names are stored once and entries link to them by integer
      IDs. Entry metadata stores mtime, size, and a recent-activity timestamp
      based on create/modify time for fast --recent queries.
      Small change sets are merge-diffed through a memory-mapped manifest and
      published as cumulative snapshot deltas; large changes use in-memory ID
      assignment and batched full reconstruction. Sidecars are atomically
      replaced after the database transaction commits.
  --index-snapshot DIR
      Rebuild only the fast-start binary snapshot from existing indexed rows.
      This does not walk the filesystem or change the indexed database rows.
  --index-purge DIR
      Remove indexed rows for DIR and all indexed children from the global
      database and delete their fast-start snapshots. Existing roots are
      canonicalized; missing roots are normalized lexically, so stale rows can
      be removed after a drive is disconnected.
  --timeout N
      Optional foreground search deadline, including indexed searches.
      Default: no timeout.
      Examples: --timeout 10, --timeout 10s, --timeout 2m
      An explicit --timeout 0 expires immediately; it does not mean unlimited.
      Ctrl+C terminates a foreground search without waiting for a deadline.
      Daemon startup/handshake communication remains bounded independently;
      accepted queries have no default result-read timeout. A supplied positive
      duration is also used for daemon result reads, not as a global SQL deadline.
  --bypass, -b
      Force treating the search_dir as a pattern, even if it exists as
      a directory.
  --version, -V
      Show version and exit.
```
