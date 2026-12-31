pub(crate) fn usage() -> String {
    let txt = r#"A parallel recursive file searcher (unearth)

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
                       [--watch ROOT ...] [--watch-status|--watch-status-json] [--watch-metrics FILE]
                       [--color=auto|always|never] [--hyperlink]
                       [--case-sensitive] [--lossless-paths]
                       [--highlight-match|--match-red]
  unearth (--version|-V)

Arguments:
   <filename/dirname>:
      The file or directory name to search for. Supports exact and partial
      matching by default; use --regex/-r for regex matching.

   SEARCH MATRIX:

   Goal           | Shorthand        | Wildcard Format        | Regex Format
   ---------------|------------------|------------------------|-------------------
   Contains (All) | abc              | "*abc*"                | -r "abc"
   Contains (File)| abc -f           | "*abc*" -f             | -r "abc" -f
   Contains (Dir) | abc -d           | "*abc*" -d             | -r "abc" -d
   Exact (All)    | -                | -                      | -r "^abc$"
   Exact (File)   | -                | -                      | -r "^abc$" -f
   Exact (Dir)    | /abc/            | -                      | -r "^abc$" -d
   Starts (All)   | /abc             | "abc*"                 | -r "^abc"
   Starts (File)  | /abc -f          | "abc*" -f              | -r "^abc" -f
   Starts (Dir)   | /abc -d          | "abc*" -d              | -r "^abc" -d
   Ends (All)     | -                | "*abc"                 | -r "abc$"
   Ends (File)    | -                | "*abc" -f              | -r "abc$" -f
   Ends (Dir)     | abc/             | "*abc" -d              | -r "abc$" -d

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
   ---------------|-----------|-----------------|----------------
   Contains       | abc       | "*abc*"         | -r "abc"
   Exact          | /abc/     | -               | -r "^abc$"
   Starts         | /abc      | "abc*"          | -r "^abc"
   Ends           | abc/      | "*abc"          | -r "abc$"

   Note: If the 1st check (Literal Path) fails, the script performs a global
   directory match pass before searching within matched directories.

   --full/-F uses the basename for a single plain name. A path pattern
   (containing /) or regex also checks the path. With --contains-all or
   multiple terms it checks the whole path; for multiple terms, at least
   one must also match the basename.

   Example: unearth -F src main     # Both terms in the path, one in the name
   Example: unearth -F --contains-all test  # Include descendants of test/

   Notes:
  - Use quotes around patterns containing $ or * to prevent shell expansion.
  - Regex mode is only enabled with --regex/-r.
  - Searches have no time limit by default. Ctrl+C cancels a foreground search.
    --timeout N opts into a deadline in seconds (also Ns or Nm). An explicit
    --timeout 0 expires immediately; it does not mean unlimited.
  - --highlight-match (alias: --match-red) shows matched text in red inside
    output paths.
  - --hyperlink emits split file:// hyperlinks. The parent-directory link
    includes ?select= so PCManFM can preselect the matching file or directory.
  - --counts prints match counts grouped by parent folder.
    This mode outputs summary rows instead of full match paths.
  - --snapshot-cache prints the last complete snapshot for this exact command
    immediately, then refreshes that snapshot in the background. Timed-out
    scans do not replace an existing snapshot. Background snapshot refreshes
    retain a 24-hour safety timeout unless --timeout is passed explicitly.
  - --live (alias: --no-index) forces a live filesystem traversal. It never
    reads, opens, creates, or refreshes the SQLite index, including for full-path
    (-F) searches.
  - --index queries the global pooled path database in
    ~/.cache/fsx/index/fsx.db instead of walking the filesystem. It
    returns current DB rows immediately and starts one background refresh when
    the root is missing or stale, unless a clean --watch owner covers it.
  - --index-if-watched queries that database only when a clean live watcher
    covers the requested search root. Otherwise it performs the normal live
    filesystem scan. This is intended for shell functions that need an
    automatic indexed-or-scan fallback.
    Recursive directory sizes use SQL aggregation when that clean index has a
    stored size for every regular file in the subtree; incomplete subtrees
    fall back to the live filesystem size walker.
    Full-path (-F) searches use the same fallback automatically when a clean
    watcher covers the root; --index-if-watched remains available explicitly.
  - --index-binary writes --index results as repeated little-endian
    u32-length-prefixed path bytes instead of newline-delimited text.
  - --case-sensitive disables the default case-insensitive pattern matching.
  - --lossless-paths percent-encodes invalid filename bytes as %XX in textual
    output so paths can be transported without replacement characters.
  - --recent N queries the indexed database for the N most recently
    created-or-modified entries under DIR (or '.' when DIR is omitted), ordered
    newest-first. It synchronously refreshes the covering indexed root before
    querying unless a clean --watch owner covers it, so results are never
    intentionally taken from a stale snapshot. Filtering is performed in SQL
    before the result metadata is rendered. Files,
    directories, and symlinks are included by default; use -f or -d to restrict
    the type. Terms before DIR filter results; --full/-F matches them against the
    complete path. Add --long/-l to show the activity date and
    size.
  - --index-refresh DIR rebuilds the indexed rows for DIR in that global
    database and atomically replaces its fast-start binary snapshot. Directory
    paths and repeated entry names are stored once and entries link to them by
    integer IDs. Unchanged path/kind fingerprints skip database and snapshot
    reconstruction. Small changes are merge-diffed through a memory-mapped
    manifest and published as snapshot deltas; large changes compact fresh base
    files using in-memory ID assignment and batched full reconstruction.
  - --index-snapshot DIR rebuilds only the fast-start binary snapshot from
    existing indexed rows without walking the filesystem.
  - --index-purge DIR removes indexed rows for DIR and all indexed children.
    Existing roots are canonicalized; missing roots are normalized lexically.
  - --watch ROOT ... is retained as a compatibility alias for starting the live index owner.
    Prefer the separate `fsxd` executable. It performs
    an initial scan, then batches create/modify/delete/rename events into the same pooled SQLite
    database. fanotify is preferred when the kernel and permissions support filesystem file
    handles; inotify is used as the recursive fallback. The owner is exclusive per root; a new
    invocation asks an existing owner for graceful shutdown before replacing it. It records a
    boot ID, process start time, and heartbeat. Queue overflow, unmounts, unsupported
    event resolution, and new mount points trigger a scoped reconciliation scan instead of
    silently losing entries. Periodic safety scans are disabled by default; set
    UNEARTH_WATCH_RECONCILE_SECS to a positive number to enable them. This command stays in
    the foreground until interrupted. Starting a watcher for an already watched root asks the
    existing owner to stop and replaces it with the new options.
  - --watch-status prints live watcher state recorded in the pooled database and exits.
    It marks a state stopped when the recorded watcher process is no longer alive.
  - --watch-status-json prints a bounded, read-only JSON diagnostic snapshot. It never
    mutates the database and returns an unavailable snapshot if SQLite cannot be read quickly.
  - --watch-metrics FILE samples the watch process once per second and writes a TSV report,
    truncating it at startup. It contains current RSS/virtual memory, user/system CPU time,
    CPU percentage, thread count, event throughput, and refresh/database timings. Collection
    expires after 300 seconds or 16 MiB by default; use --watch-metrics-ttl and
    --watch-metrics-max-bytes to set smaller bounds.
  - --sizes prints compact sizes as SIZE<TAB>PATH (max 6 chars including
    unit, e.g., 1.111M, 111.1M),
    using recursive directory totals for directory matches.
    For top-level system trees under / (/mnt, /media, /dev, /proc, /sys, /run),
    size is shown as '-' to avoid expensive recursive traversal.
  - --limit N returns at most N listed results. With --sort, unearth selects
    only the best N entries before sorting that subset. --counts ignores it.
  - --reverse reverses the final result order. When combined with --limit,
    the limit is selected first, then the selected results are reversed.
  - Name contains-all mode is implicit with 2+ plain positional terms
    (legacy name+search_dir selector forms still use search_dir mode),
    or enabled by --contains-all:
    unearth WORD1 WORD2 [WORD3 ...] [PATH]
    It finds filenames/paths containing all words in any order.
    PATH is implicit only if the last arg is absolute (/x), explicit relative
    (./x, ../x, ~/x), or contains a slash (a/b). A bare token like "folder1"
    is treated as a word unless --path folder1 is used.
  - On NTFS-like filesystems (ntfs, ntfs3, fuseblk), recursive directory size
    scans attempt an MFT fast path and fall back automatically.
    Set UNEARTH_NTFS_DEBUG=1 to print fast-path status.
  - Plain patterns are contains. For exact matches use regex anchors
    (e.g., --regex "^word$"), or /word/ for exact-directory shorthand.
"#;
    txt.to_string()
}
