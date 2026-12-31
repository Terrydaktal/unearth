use super::model::{ContainsAllSpec, Options, SearchDirMode, SearchResult, TypeFlag};
use super::patterns::parse_search_dir;
use super::presentation::can_stream_rendered;
use super::scan_status::LiveScanStatus;
use super::streaming::STREAM_FLUSH_INTERVAL;
use crossbeam_channel::Sender;
use regex::Regex;
use std::env;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub(crate) struct PathInfo {
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
}

#[derive(Clone)]
struct SimpleIgnoreRules {
    matcher: fsx::ignore::IgnoreMatcher,
    root: PathBuf,
}

fn load_simple_ignore_rules(dir: &Path) -> SimpleIgnoreRules {
    let root = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let matcher = fsx::ignore::IgnoreMatcher::from_search_root(&root)
        .expect("fsx ignore matcher construction cannot fail");
    SimpleIgnoreRules { matcher, root }
}

/// Preserve large throughput batches without holding sparse matches until the
/// directory is exhausted. A root shares its first-publication marker with all
/// descendants; the first match is prompt, not a singleton for every directory.
struct MatchBatch<'a, T> {
    sender: &'a Sender<Vec<T>>,
    items: Vec<T>,
    capacity: usize,
    first_match: Option<&'a AtomicBool>,
    responsive: bool,
    last_published: Option<Instant>,
    pending_since: Option<Instant>,
}

impl<'a, T> MatchBatch<'a, T> {
    fn new(
        sender: &'a Sender<Vec<T>>,
        capacity: usize,
        first_match: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            sender,
            items: Vec::new(),
            capacity,
            first_match,
            responsive: first_match.is_some(),
            last_published: first_match.map(|_| Instant::now()),
            pending_since: None,
        }
    }

    fn push(&mut self, item: T) -> bool {
        self.items.push(item);
        // Only the first match in each directory needs to consult this shared
        // marker. Nonmatching entries never perform additional atomic accesses.
        let publish_first = self
            .first_match
            .take()
            .is_some_and(|first| !first.swap(true, Ordering::Relaxed));
        if publish_first || self.items.len() >= self.capacity {
            return self.flush();
        }
        if self.responsive && self.pending_since.is_none() {
            // An isolated match after an idle period should leave before the
            // next read_dir call, which can itself block on a slow filesystem.
            // Anchor the cadence at the previous publication, not this match.
            self.pending_since = self.last_published;
            return self.flush_due_at(Instant::now());
        }
        true
    }

    fn flush_due(&mut self) -> bool {
        // Avoid reading the clock at all while a search has no pending matches,
        // including capacity-only batches used for sorted/aggregate output.
        if self.pending_since.is_none() {
            return true;
        }
        self.flush_due_at(Instant::now())
    }

    fn flush_due_at(&mut self, now: Instant) -> bool {
        if self
            .pending_since
            .is_some_and(|since| now.saturating_duration_since(since) >= STREAM_FLUSH_INTERVAL)
        {
            return self.flush();
        }
        true
    }

    fn flush(&mut self) -> bool {
        self.pending_since = None;
        if self.items.is_empty() {
            return true;
        }
        if self.responsive {
            self.last_published = Some(Instant::now());
        }
        self.sender.send(std::mem::take(&mut self.items)).is_ok()
    }
}

struct Ancestor {
    identity: (u64, u64),
    parent: Option<Arc<Ancestor>>,
}
struct Directory {
    path: PathBuf,
    parent: Option<Arc<Ancestor>>,
}

pub(crate) struct LiveWalk<'a> {
    pub(crate) options: &'a Options,
    pub(crate) regex: &'a Regex,
    pub(crate) catch_all: bool,
    pub(crate) full_path: bool,
    pub(crate) kind: Option<TypeFlag>,
    pub(crate) recursive: bool,
    pub(crate) serial: bool,
    pub(crate) stop: &'a AtomicBool,
    pub(crate) status: &'a LiveScanStatus,
}

impl LiveWalk<'_> {
    pub(crate) fn paths(&self, root: PathBuf, sender: &Sender<Vec<PathInfo>>) {
        self.run(root, sender, 512, true, |path, is_dir, _| PathInfo {
            path,
            is_dir,
        });
    }

    pub(crate) fn results(
        &self,
        root: PathBuf,
        sender: &Sender<Vec<SearchResult>>,
        needs_metadata: bool,
    ) {
        let opts = self.options;
        self.run(
            root,
            sender,
            256,
            can_stream_rendered(opts),
            |path, is_dir, is_symlink| {
                let encode = opts.lossless_paths || (opts.cache_output && path.to_str().is_none());
                let metadata = if needs_metadata {
                    path.symlink_metadata()
                        .map_err(|_| self.status.record_error())
                        .ok()
                } else {
                    None
                };
                let mut text = if encode {
                    fsx::encode_lossless_path(&path)
                } else {
                    path.into_os_string()
                        .into_string()
                        .unwrap_or_else(|p| p.to_string_lossy().into_owned())
                };
                if is_dir && !text.ends_with('/') {
                    text.push('/');
                }
                SearchResult {
                    path: text,
                    path_encoded: encode,
                    is_dir,
                    is_symlink,
                    metadata,
                    indexed_activity_nanos: None,
                    indexed_size: None,
                }
            },
        );
    }

    fn run<T: Send>(
        &self,
        root: PathBuf,
        sender: &Sender<Vec<T>>,
        capacity: usize,
        responsive: bool,
        project: impl Fn(PathBuf, bool, bool) -> T + Sync,
    ) {
        use std::os::unix::fs::MetadataExt;
        let opts = self.options;
        let rules = opts.respect_ignore.then(|| load_simple_ignore_rules(&root));
        let first = AtomicBool::new(false);
        let initial = Directory {
            path: root.clone(),
            parent: None,
        };
        fsx::discovery::current_tasks(
            initial,
            |dir| self.serial || (!opts.threads_explicit && removable_boundary(&dir.path)),
            |task, stack| {
                if self.stop.load(Ordering::Relaxed) {
                    return;
                }
                let dir = &task.path;
                // Identity is branch-local. Aliases to the same directory can be
                // requested independently but links to ancestors cannot loop.
                let parent = if opts.follow_links {
                    let Ok(meta) = dir.metadata() else {
                        self.status.record_error();
                        return;
                    };
                    let identity = (meta.dev(), meta.ino());
                    let mut ancestor = task.parent.as_deref();
                    while let Some(node) = ancestor {
                        if identity == node.identity {
                            return;
                        }
                        ancestor = node.parent.as_deref();
                    }
                    Some(Arc::new(Ancestor {
                        identity,
                        parent: task.parent.clone(),
                    }))
                } else {
                    None
                };
                use fsx::scan::{
                    walk::{read_names, Action},
                    SymlinkMode,
                };
                // An explicit starting path may point at a directory symlink.
                // Descendants are physical unless following was requested.
                let links = if opts.follow_links || dir == &root {
                    SymlinkMode::Follow
                } else {
                    SymlinkMode::DoNotFollow
                };
                let mut batch = MatchBatch::new(sender, capacity, responsive.then_some(&first));
                let start = stack.len();
                let mut index = 0usize;
                let result = read_names(dir, links, |entry| {
                    // Always check before filters, even when matches are sparse.
                    if !batch.flush_due() {
                        self.stop.store(true, Ordering::Relaxed);
                        return Ok(Action::Prune);
                    }
                    if index.is_multiple_of(64) && self.stop.load(Ordering::Relaxed) {
                        return Ok(Action::Prune);
                    }
                    index += 1;
                    let name = entry.name;
                    let bytes = name.as_bytes();
                    if opts.visible_only && bytes.starts_with(b".") {
                        return Ok(Action::Skip);
                    }
                    let Ok(kind) = entry.resolved_kind() else {
                        self.status.record_error();
                        return Ok(Action::Skip);
                    };
                    let symlink = kind == fsx::EntryKind::Symlink;
                    let mut path = None;
                    let is_dir = kind.is_dir()
                        || (symlink
                            && opts.follow_links
                            && fs::metadata(path.get_or_insert_with(|| entry.path()))
                                .is_ok_and(|m| m.is_dir()));
                    if let Some(rules) = &rules {
                        let file = path.get_or_insert_with(|| entry.path());
                        let relative = file.strip_prefix(&root).unwrap_or(file);
                        if rules.matcher.is_ignored(&rules.root.join(relative), is_dir) {
                            return Ok(Action::Skip);
                        }
                    }
                    let descend = self.recursive && is_dir && !prune_root_child(dir, bytes);
                    let wanted = match self.kind {
                        Some(TypeFlag::File) => !is_dir,
                        Some(TypeFlag::Dir) => is_dir,
                        None => true,
                    };
                    let matches = wanted
                        && (self.catch_all
                            || self.regex.is_match(&name.to_string_lossy())
                            || (self.full_path
                                && self.regex.is_match(
                                    &path.get_or_insert_with(|| entry.path()).to_string_lossy(),
                                )));
                    if !matches && !descend {
                        return Ok(Action::Skip);
                    }
                    let path = path.unwrap_or_else(|| entry.path());
                    if !matches {
                        stack.push(Directory {
                            path,
                            parent: parent.clone(),
                        });
                        return Ok(Action::Skip);
                    }
                    if descend {
                        stack.push(Directory {
                            path: path.clone(),
                            parent: parent.clone(),
                        });
                    }
                    if !batch.push(project(path, is_dir, symlink)) {
                        self.stop.store(true, Ordering::Relaxed);
                        return Ok(Action::Prune);
                    }
                    Ok(Action::Visit)
                });
                if result.is_err() {
                    self.status.record_error();
                }
                stack[start..].reverse();
                if !batch.flush() {
                    self.stop.store(true, Ordering::Relaxed);
                }
            },
        );
    }
}

pub(crate) fn normalize_dir_key(path: &str) -> String {
    let normalized = fsx::path::normalize_lexical(Path::new(path));
    if normalized == Path::new("/") {
        "/".to_string()
    } else {
        normalized
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string()
    }
}

fn volatile_name(name: &[u8]) -> bool {
    matches!(name, b"proc" | b"sys" | b"dev" | b"run")
}

pub(crate) fn prune_root_child(parent: &Path, name: &[u8]) -> bool {
    parent.as_os_str().as_bytes() == b"/" && volatile_name(name)
}

pub(crate) fn volatile_tree(path: &Path) -> bool {
    path.as_os_str()
        .as_bytes()
        .strip_prefix(b"/")
        .and_then(|suffix| suffix.split(|&b| b == b'/').next())
        .is_some_and(volatile_name)
}

pub(crate) fn should_skip_root_size_tree(path: &str) -> bool {
    let path = fsx::path::normalize_lexical(Path::new(path));
    volatile_tree(&path) || path.starts_with("/mnt") || path.starts_with("/media")
}

// A search from / may span removable drives. Keep that boundary cheap:
// storage topology is resolved at scan roots, never in the recursive loop.
fn removable_boundary(path: &Path) -> bool {
    path == Path::new("/media")
        || (cfg!(target_os = "android")
            && (path == Path::new("/storage") || path == Path::new("/mnt")))
}

pub(crate) fn root_prefers_single_thread(path: &Path) -> bool {
    path.starts_with("/media")
        || (cfg!(target_os = "android")
            && (path.starts_with("/storage") || path.starts_with("/mnt")))
}

#[cfg(feature = "index")]
pub(crate) fn scan_threads_for_root(opts: &Options, root: &Path, default: usize) -> usize {
    root_threads(opts, root, |kind| kind.scan_threads(default))
}

pub(super) fn live_threads_for_root(opts: &Options, root: &Path, default: usize) -> usize {
    root_threads(opts, root, |kind| {
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        live_workers(kind, default, available)
    })
}

fn live_workers(kind: fsx::storage::StorageKind, default: usize, available: usize) -> usize {
    fsx::storage::Workload::Search { default }.workers(kind, available)
}

fn root_threads(
    opts: &Options,
    root: &Path,
    automatic: impl FnOnce(fsx::storage::StorageKind) -> usize,
) -> usize {
    if opts.threads_explicit {
        return opts.threads_override.max(1);
    }
    if removable_boundary(root) {
        return 1;
    }
    let kind = fsx::storage::for_path(root);
    if kind == fsx::storage::StorageKind::Unknown && root_prefers_single_thread(root) {
        return 1;
    }
    automatic(kind)
}

pub(crate) fn effective_search_root(
    opts: &Options,
    content_spec: Option<&ContainsAllSpec>,
) -> Option<PathBuf> {
    if let Some(spec) = content_spec {
        return fs::canonicalize(&spec.root)
            .ok()
            .or_else(|| Some(spec.root.clone()));
    }
    if opts.force_full {
        if opts.positional.len() > 1 {
            if let Some(last) = opts.positional.last() {
                if Path::new(last).is_dir() {
                    return fs::canonicalize(last)
                        .ok()
                        .or_else(|| Some(PathBuf::from(last)));
                }
            }
        }
        return env::current_dir()
            .ok()
            .and_then(|p| fs::canonicalize(p).ok().or(Some(PathBuf::from("."))));
    }
    if opts.positional.len() > 1 {
        match parse_search_dir(
            &opts.positional[1],
            opts.regex_mode,
            opts.force_pattern_mode,
        ) {
            SearchDirMode::Path(p) => {
                return fs::canonicalize(&p).ok().or_else(|| Some(PathBuf::from(p)));
            }
            SearchDirMode::Pattern(_) => return None,
        }
    }
    env::current_dir()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok().or(Some(PathBuf::from("."))))
}

pub(crate) fn effective_threads_override(
    opts: &Options,
    content_spec: Option<&ContainsAllSpec>,
) -> usize {
    if opts.threads_explicit {
        return opts.threads_override;
    }
    let root = effective_search_root(opts, content_spec).unwrap_or_else(|| PathBuf::from("/"));
    live_threads_for_root(opts, &root, opts.threads_override)
}

pub(crate) fn initialize_search_workers(
    opts: &Options,
    content_spec: Option<&ContainsAllSpec>,
) -> bool {
    let threads = effective_threads_override(opts, content_spec);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global();
    threads == 1
}

#[cfg(test)]
#[test]
fn live_worker_limits_follow_storage_and_cpu_budget() {
    use fsx::storage::StorageKind::*;
    for default in [8, 12] {
        assert_eq!(live_workers(Nvme, default, 32), 12);
        assert_eq!(live_workers(Nvme, default, 4), 4);
        assert_eq!(live_workers(Ssd, default, 32), 8);
        assert_eq!(live_workers(Hdd, default, 32), 1);
        assert_eq!(live_workers(Unknown, default, 32), default);
        assert_eq!(live_workers(Unknown, default, 4), 4);
    }
}

#[cfg(test)]
mod match_batch_tests {
    use super::{MatchBatch, STREAM_FLUSH_INTERVAL};
    use crossbeam_channel::{unbounded, TryRecvError};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn first_match_is_immediate_but_descendants_keep_throughput_batches() {
        let (sender, receiver) = unbounded();
        let first_match = AtomicBool::new(false);
        let mut root = MatchBatch::new(&sender, 3, Some(&first_match));
        assert!(root.push("first"));
        assert_eq!(receiver.try_recv().unwrap(), ["first"]);
        assert!(first_match.load(Ordering::Relaxed));
        assert!(root.pending_since.is_none());

        let mut child = MatchBatch::new(&sender, 3, Some(&first_match));
        child.last_published = Some(Instant::now() + Duration::from_secs(60));
        assert!(child.push("second"));
        assert!(child.push("third"));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        assert!(child.push("fourth"));
        assert_eq!(receiver.try_recv().unwrap(), ["second", "third", "fourth"]);
        assert!(child.pending_since.is_none());
    }

    #[test]
    fn sparse_pending_batch_expires_even_without_another_match() {
        let (sender, receiver) = unbounded();
        let first_match = AtomicBool::new(true);
        let mut batch = MatchBatch::new(&sender, 256, Some(&first_match));
        batch.last_published = Some(Instant::now() + Duration::from_secs(60));
        assert!(batch.push("sparse"));
        let started = batch.pending_since.unwrap();
        assert!(batch.flush_due_at(started + STREAM_FLUSH_INTERVAL - Duration::from_nanos(1)));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        assert!(batch.flush_due_at(started + STREAM_FLUSH_INTERVAL));
        assert_eq!(receiver.try_recv().unwrap(), ["sparse"]);
        assert!(batch.pending_since.is_none());
        assert!(batch.flush_due_at(started + STREAM_FLUSH_INTERVAL * 2));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));

        batch.last_published = Some(Instant::now() + Duration::from_secs(60));
        assert!(batch.push("next"));
        assert!(batch.pending_since.is_some());
        assert!(batch.flush());
        assert_eq!(receiver.try_recv().unwrap(), ["next"]);
    }

    #[test]
    fn isolated_match_after_idle_is_published_before_the_next_directory_read() {
        let (sender, receiver) = unbounded();
        let first_match = AtomicBool::new(true);
        let mut batch = MatchBatch::new(&sender, 256, Some(&first_match));
        batch.last_published = Some(Instant::now() - STREAM_FLUSH_INTERVAL);
        assert!(batch.push("isolated"));
        assert_eq!(receiver.try_recv().unwrap(), ["isolated"]);
        assert!(batch.pending_since.is_none());
        batch.last_published = Some(Instant::now() + Duration::from_secs(60));
        assert!(batch.push("dense-next"));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn sorted_and_aggregate_batches_have_no_latency_clock_or_first_singleton() {
        let (sender, receiver) = unbounded();
        let mut batch = MatchBatch::new(&sender, 2, None);
        assert!(batch.push("one"));
        assert!(batch.pending_since.is_none());
        assert!(batch.last_published.is_none());
        assert!(batch.flush_due_at(Instant::now() + STREAM_FLUSH_INTERVAL * 4));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        assert!(batch.push("two"));
        assert_eq!(receiver.try_recv().unwrap(), ["one", "two"]);
        assert!(batch.flush());
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn closed_consumer_stops_initial_and_delayed_publication() {
        let (sender, receiver) = unbounded::<Vec<&str>>();
        drop(receiver);
        let first_match = AtomicBool::new(false);
        let mut first = MatchBatch::new(&sender, 256, Some(&first_match));
        assert!(!first.push("first"));

        let mut pending = MatchBatch::new(&sender, 256, Some(&first_match));
        pending.last_published = Some(Instant::now() + Duration::from_secs(60));
        assert!(pending.push("later"));
        let started = pending.pending_since.unwrap();
        assert!(!pending.flush_due_at(started + STREAM_FLUSH_INTERVAL));
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::LiveWalk;
    use crate::app::{cli::parse_args_from, scan_status::LiveScanStatus};
    use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
    use regex::Regex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    fn cancel_after_first_batch<T>(
        receiver: Receiver<Vec<T>>,
        stop: Arc<AtomicBool>,
        worker: JoinHandle<()>,
    ) -> usize {
        let deadline = Instant::now() + Duration::from_secs(2);
        while receiver.is_empty() {
            assert!(
                Instant::now() < deadline,
                "walker never produced its first batch"
            );
            std::thread::yield_now();
        }
        // Capacity one holds the producer at a known publication boundary;
        // cancellation cannot race ahead of its initial directory-entry check.
        stop.store(true, Ordering::Relaxed);
        let mut rows = 0;
        loop {
            match receiver.recv_timeout(Duration::from_secs(2)) {
                Ok(batch) => rows += batch.len(),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("cancelled walker did not disconnect"),
            }
        }
        worker.join().unwrap();
        rows
    }

    #[test]
    fn both_walkers_cancel_within_a_large_directory_not_after_reading_it_all() {
        let fixture = tempfile::tempdir().unwrap();
        for index in 0..4096 {
            std::fs::File::create(fixture.path().join(format!("entry-{index}"))).unwrap();
        }

        let root = fixture.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = stop.clone();
        let (sender, receiver) = bounded(1);
        let worker = std::thread::spawn(move || {
            let options = parse_args_from(["--live".into(), "*".into()]).unwrap();
            LiveWalk {
                options: &options,
                regex: &Regex::new(".*").unwrap(),
                catch_all: true,
                full_path: false,
                kind: None,
                recursive: true,
                serial: true,
                stop: &stop_worker,
                status: &LiveScanStatus::default(),
            }
            .paths(root, &sender);
        });
        assert!(cancel_after_first_batch(receiver, stop, worker) <= 1024);

        let root = fixture.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = stop.clone();
        let (sender, receiver) = bounded(1);
        let worker = std::thread::spawn(move || {
            let options = parse_args_from(["--live".into(), "*".into()]).unwrap();
            LiveWalk {
                options: &options,
                regex: &Regex::new(".*").unwrap(),
                catch_all: true,
                full_path: false,
                kind: None,
                recursive: true,
                serial: true,
                stop: &stop_worker,
                status: &LiveScanStatus::default(),
            }
            .results(root, &sender, false);
        });
        assert!(cancel_after_first_batch(receiver, stop, worker) <= 512);
    }
}
