use super::model::{ContainsAllSpec, MountInfo, Options, SearchDirMode, SearchResult, TypeFlag};
use super::patterns::parse_search_dir;
use super::presentation::can_stream_rendered;
use super::scan_status::LiveScanStatus;
use super::streaming::STREAM_FLUSH_INTERVAL;
use super::{NTFS_FS_TYPES, ROOT_SIZE_SKIP_TREES};
use crossbeam_channel::Sender;
use jwalk::WalkDir;
use rayon::prelude::*;
use regex::Regex;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub(crate) struct PathInfo {
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
}

#[derive(Clone)]
pub(crate) struct SimpleIgnoreRules {
    matcher: fsx::ignore::IgnoreMatcher,
    root: PathBuf,
}

pub(crate) fn load_simple_ignore_rules(dir: &Path) -> SimpleIgnoreRules {
    let root = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let matcher = fsx::ignore::IgnoreMatcher::from_search_root(&root)
        .expect("fsx ignore matcher construction cannot fail");
    SimpleIgnoreRules { matcher, root }
}

pub(crate) fn is_simple_ignored_name(path: &Path, is_dir: bool, rules: &SimpleIgnoreRules) -> bool {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        rules.root.join(path)
    };
    rules.matcher.is_ignored(&path, is_dir)
}

type VisitedDirs = Option<Arc<Vec<PathBuf>>>;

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

fn enter_directory(path: &Path, follow_links: bool, visited: &VisitedDirs) -> (bool, VisitedDirs) {
    if !follow_links {
        return (true, None);
    }
    let Ok(canonical) = fs::canonicalize(path) else {
        return (true, visited.clone());
    };
    if visited
        .as_ref()
        .is_some_and(|paths| paths.iter().any(|seen| seen == &canonical))
    {
        return (false, visited.clone());
    }
    let mut next = visited.as_deref().map_or_else(Vec::new, ToOwned::to_owned);
    next.push(canonical);
    (true, Some(Arc::new(next)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn walk_fast(
    dir: PathBuf,
    re: &Regex,
    is_catch_all: bool,
    tx: &Sender<Vec<PathInfo>>,
    visible_only: bool,
    respect_ignore: bool,
    no_recurse: bool,
    follow_links: bool,
    type_flag: Option<TypeFlag>,
    full_path_match: bool,
    serial_subtree: bool,
    threads_explicit: bool,
    timeout_flag: &Arc<AtomicBool>,
    scan_status: &LiveScanStatus,
) {
    let visited = None;
    let first_match = AtomicBool::new(false);
    walk_fast_inner(
        dir,
        re,
        is_catch_all,
        tx,
        visible_only,
        respect_ignore,
        no_recurse,
        follow_links,
        type_flag,
        full_path_match,
        serial_subtree,
        threads_explicit,
        timeout_flag,
        scan_status,
        None,
        visited,
        &first_match,
    );
}

#[allow(clippy::too_many_arguments)]
fn walk_fast_inner(
    dir: PathBuf,
    re: &Regex,
    is_catch_all: bool,
    tx: &Sender<Vec<PathInfo>>,
    visible_only: bool,
    respect_ignore: bool,
    no_recurse: bool,
    follow_links: bool,
    type_flag: Option<TypeFlag>,
    full_path_match: bool,
    serial_subtree: bool,
    threads_explicit: bool,
    timeout_flag: &Arc<AtomicBool>,
    scan_status: &LiveScanStatus,
    inherited_ignore: Option<Arc<SimpleIgnoreRules>>,
    visited: VisitedDirs,
    first_match: &AtomicBool,
) {
    if timeout_flag.load(Ordering::Relaxed) {
        return;
    }
    let (should_enter, visited) = enter_directory(&dir, follow_links, &visited);
    if !should_enter {
        return;
    }
    let Ok(read_dir) = fs::read_dir(&dir) else {
        scan_status.record_error();
        return;
    };
    let ignore_rules = if respect_ignore {
        Some(inherited_ignore.unwrap_or_else(|| Arc::new(load_simple_ignore_rules(&dir))))
    } else {
        None
    };
    let mut subdirs = Vec::new();
    let mut local_buf = MatchBatch::new(tx, 512, Some(first_match));
    for (entry_index, entry_res) in read_dir.enumerate() {
        // Check before filters and their early continues as sparse matches can
        // otherwise remain hidden while subsequent entries do not match.
        if !local_buf.flush_due() {
            return;
        }
        // A single directory may contain millions of entries. Do not defer
        // cancellation until all of it has been collected for recursion.
        if entry_index % 64 == 0 && timeout_flag.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry_res else {
            scan_status.record_error();
            continue;
        };
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        if visible_only && name_bytes.starts_with(b".") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            scan_status.record_error();
            continue;
        };
        let mut path = if respect_ignore || (file_type.is_symlink() && follow_links) {
            Some(entry.path())
        } else {
            None
        };
        let is_symlink = file_type.is_symlink();
        let mut is_dir = file_type.is_dir();
        if is_symlink && follow_links {
            if let Ok(meta) = fs::metadata(path.as_ref().expect("symlink path initialized")) {
                if meta.is_dir() {
                    is_dir = true;
                }
            }
        }
        if let Some(rules) = &ignore_rules {
            let path_ref = path.get_or_insert_with(|| entry.path());
            if is_simple_ignored_name(path_ref, is_dir, rules) {
                continue;
            }
        }
        let skip_type = match type_flag {
            Some(TypeFlag::File) => is_dir,
            Some(TypeFlag::Dir) => !is_dir,
            None => false,
        };
        if !skip_type {
            let is_match = if is_catch_all {
                true
            } else if full_path_match {
                let path_ref = path.get_or_insert_with(|| entry.path());
                re.is_match(path_ref.to_string_lossy().as_ref())
            } else {
                re.is_match(name.to_string_lossy().as_ref())
            };
            if is_match {
                let path_ref = path.get_or_insert_with(|| entry.path());
                if !local_buf.push(PathInfo {
                    path: path_ref.clone(),
                    is_dir,
                }) {
                    return;
                }
            }
        }
        if is_dir
            && !no_recurse
            && !(dir.as_os_str().as_bytes() == b"/"
                && (name_bytes == b"proc"
                    || name_bytes == b"sys"
                    || name_bytes == b"dev"
                    || name_bytes == b"run"))
        {
            if is_symlink && !follow_links {
                continue;
            }
            subdirs.push(path.unwrap_or_else(|| entry.path()));
        }
    }
    if !local_buf.flush() {
        return;
    }
    if timeout_flag.load(Ordering::Relaxed) {
        return;
    }
    if serial_subtree {
        for subdir in subdirs {
            walk_fast_inner(
                subdir,
                re,
                is_catch_all,
                tx,
                visible_only,
                respect_ignore,
                no_recurse,
                follow_links,
                type_flag,
                full_path_match,
                true,
                threads_explicit,
                timeout_flag,
                scan_status,
                ignore_rules.clone(),
                visited.clone(),
                first_match,
            );
        }
    } else {
        subdirs
            .into_par_iter()
            .for_each_with(tx.clone(), |tx_clone, subdir| {
                let next_serial = !threads_explicit && removable_boundary(&subdir);
                walk_fast_inner(
                    subdir,
                    re,
                    is_catch_all,
                    tx_clone,
                    visible_only,
                    respect_ignore,
                    no_recurse,
                    follow_links,
                    type_flag,
                    full_path_match,
                    next_serial,
                    threads_explicit,
                    timeout_flag,
                    scan_status,
                    ignore_rules.clone(),
                    visited.clone(),
                    first_match,
                );
            });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn walk_rayon_worker(
    dir: PathBuf,
    re: &Regex,
    is_catch_all: bool,
    tx: &Sender<Vec<SearchResult>>,
    opts: &Options,
    type_flag: Option<TypeFlag>,
    full_path_match: bool,
    prune_matched_dir_subtrees: bool,
    needs_metadata: bool,
    serial_subtree: bool,
    timeout_flag: &Arc<AtomicBool>,
    scan_status: &LiveScanStatus,
) {
    let visited = None;
    let first_match = AtomicBool::new(false);
    walk_rayon_worker_inner(
        dir,
        re,
        is_catch_all,
        tx,
        opts,
        type_flag,
        full_path_match,
        prune_matched_dir_subtrees,
        needs_metadata,
        serial_subtree,
        timeout_flag,
        scan_status,
        None,
        visited,
        can_stream_rendered(opts).then_some(&first_match),
    );
}

#[allow(clippy::too_many_arguments)]
fn walk_rayon_worker_inner(
    dir: PathBuf,
    re: &Regex,
    is_catch_all: bool,
    tx: &Sender<Vec<SearchResult>>,
    opts: &Options,
    type_flag: Option<TypeFlag>,
    full_path_match: bool,
    prune_matched_dir_subtrees: bool,
    needs_metadata: bool,
    serial_subtree: bool,
    timeout_flag: &Arc<AtomicBool>,
    scan_status: &LiveScanStatus,
    inherited_ignore: Option<Arc<SimpleIgnoreRules>>,
    visited: VisitedDirs,
    first_match: Option<&AtomicBool>,
) {
    if timeout_flag.load(Ordering::Relaxed) {
        return;
    }
    let (should_enter, visited) = enter_directory(&dir, opts.follow_links, &visited);
    if !should_enter {
        return;
    }
    let Ok(read_dir) = fs::read_dir(&dir) else {
        scan_status.record_error();
        return;
    };
    let ignore_rules = if opts.respect_ignore {
        Some(inherited_ignore.unwrap_or_else(|| Arc::new(load_simple_ignore_rules(&dir))))
    } else {
        None
    };
    let mut subdirs = Vec::new();
    let mut local_buf = MatchBatch::new(tx, 256, first_match);
    for (entry_index, entry_res) in read_dir.enumerate() {
        if !local_buf.flush_due() {
            return;
        }
        if entry_index % 64 == 0 && timeout_flag.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry_res else {
            scan_status.record_error();
            continue;
        };
        let name = entry.file_name();
        let name_lossy = name.to_string_lossy();
        if opts.visible_only && name_lossy.starts_with('.') {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            scan_status.record_error();
            continue;
        };
        let mut path = if opts.respect_ignore || (file_type.is_symlink() && opts.follow_links) {
            Some(entry.path())
        } else {
            None
        };
        let is_symlink = file_type.is_symlink();
        let mut is_dir = file_type.is_dir();
        if is_symlink && opts.follow_links {
            if let Ok(meta) = fs::metadata(path.as_ref().expect("symlink path initialized")) {
                if meta.is_dir() {
                    is_dir = true;
                }
            }
        }
        if let Some(rules) = &ignore_rules {
            let path_ref = path.get_or_insert_with(|| entry.path());
            if is_simple_ignored_name(path_ref, is_dir, rules) {
                continue;
            }
        }
        let skip_type = match type_flag {
            Some(TypeFlag::File) => is_dir,
            Some(TypeFlag::Dir) => !is_dir,
            None => false,
        };
        let mut matched_dir_pruned = false;
        if !skip_type {
            let is_match = if is_catch_all {
                true
            } else if full_path_match {
                let name_matches = if opts.lossless_paths {
                    re.is_match(&fsx::encode_lossless_path(Path::new(name.as_os_str())))
                } else {
                    re.is_match(name_lossy.as_ref())
                };
                name_matches
                    || if opts.lossless_paths {
                        let path_ref = path.get_or_insert_with(|| entry.path());
                        re.is_match(&fsx::encode_lossless_path(path_ref))
                    } else {
                        let path_ref = path.get_or_insert_with(|| entry.path());
                        re.is_match(path_ref.to_string_lossy().as_ref())
                    }
            } else if opts.lossless_paths {
                re.is_match(&fsx::encode_lossless_path(Path::new(name.as_os_str())))
            } else {
                re.is_match(name_lossy.as_ref())
            };
            if is_match {
                let path_ref = path.get_or_insert_with(|| entry.path());
                let mut p_str = if opts.lossless_paths {
                    fsx::encode_lossless_path(path_ref)
                } else {
                    path_ref
                        .to_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| path_ref.to_string_lossy().into_owned())
                };
                if is_dir && !p_str.ends_with('/') {
                    p_str.push('/');
                }
                if !local_buf.push(SearchResult {
                    path: p_str,
                    path_encoded: opts.lossless_paths,
                    is_dir,
                    is_symlink,
                    metadata: if needs_metadata {
                        match fs::symlink_metadata(path_ref) {
                            Ok(metadata) => Some(metadata),
                            Err(_) => {
                                scan_status.record_error();
                                None
                            }
                        }
                    } else {
                        None
                    },
                    indexed_activity_nanos: None,
                    indexed_size: None,
                }) {
                    return;
                }
                if is_dir && prune_matched_dir_subtrees {
                    matched_dir_pruned = true;
                }
            }
        }
        if is_dir && !opts.no_recurse {
            if matched_dir_pruned {
                continue;
            }
            if dir.to_str() == Some("/")
                && (name_lossy == "proc"
                    || name_lossy == "sys"
                    || name_lossy == "dev"
                    || name_lossy == "run")
            {
                continue;
            }
            if is_symlink && !opts.follow_links {
                continue;
            }
            subdirs.push(path.unwrap_or_else(|| entry.path()));
        }
    }
    if !local_buf.flush() {
        return;
    }
    if timeout_flag.load(Ordering::Relaxed) {
        return;
    }
    if serial_subtree {
        for subdir in subdirs {
            walk_rayon_worker_inner(
                subdir,
                re,
                is_catch_all,
                tx,
                opts,
                type_flag,
                full_path_match,
                prune_matched_dir_subtrees,
                needs_metadata,
                true,
                timeout_flag,
                scan_status,
                ignore_rules.clone(),
                visited.clone(),
                first_match,
            );
        }
    } else {
        subdirs
            .into_par_iter()
            .for_each_with(tx.clone(), |tx_clone, subdir| {
                let next_serial = !opts.threads_explicit && removable_boundary(&subdir);
                walk_rayon_worker_inner(
                    subdir,
                    re,
                    is_catch_all,
                    tx_clone,
                    opts,
                    type_flag,
                    full_path_match,
                    prune_matched_dir_subtrees,
                    needs_metadata,
                    next_serial,
                    timeout_flag,
                    scan_status,
                    ignore_rules.clone(),
                    visited.clone(),
                    first_match,
                );
            });
    }
}

pub(crate) fn detect_mount_info(path: &Path) -> Option<MountInfo> {
    fsx::mount::mount_for_path(path).map(|mount| MountInfo {
        device: mount.source,
        mount_point: mount.mount_point,
        fs_type: mount.filesystem,
    })
}

pub(crate) fn ntfs_file_logical_size(file: &ntfs::NtfsFile, device: &mut fs::File) -> u64 {
    fsx::ntfs::data_logical_size(file, device)
}

pub(crate) fn ntfs_find_subdir_record(
    ntfs: &ntfs::Ntfs,
    device: &mut fs::File,
    start_record: u64,
    rel_path: &Path,
) -> Option<u64> {
    let mut current_record = start_record;
    if rel_path.as_os_str().is_empty() {
        return Some(current_record);
    }
    for component in rel_path.components() {
        let name = match component {
            Component::Normal(name) => name.to_string_lossy().to_string(),
            _ => continue,
        };
        let dir_file = ntfs.file(device, current_record).ok()?;
        let index = dir_file.directory_index(device).ok()?;
        let mut entries = index.entries();
        let mut seen_records = HashSet::<u64>::new();
        let mut next_record: Option<u64> = None;
        while let Some(entry_result) = entries.next(device) {
            let entry = match entry_result {
                Ok(e) => e,
                Err(_) => continue,
            };
            let entry_name = match fsx::ntfs::best_filename(&entry) {
                Some(n) => n,
                None => continue,
            };
            if entry_name == "." || entry_name == ".." {
                continue;
            }
            let child_record = entry.file_reference().file_record_number();
            if !seen_records.insert(child_record) {
                continue;
            }
            if entry_name == name {
                next_record = Some(child_record);
                break;
            }
        }
        current_record = next_record?;
    }
    Some(current_record)
}

pub(crate) fn ntfs_scan_subtree_record(
    ntfs: &ntfs::Ntfs,
    device: &mut fs::File,
    top_record: u64,
    count_files: bool,
) -> (u64, u64) {
    let mut total_size = 0u64;
    let mut total_files = 0u64;
    let mut stack = vec![top_record];
    let mut seen_dirs = HashSet::<u64>::new();
    while let Some(current_record) = stack.pop() {
        if !seen_dirs.insert(current_record) {
            continue;
        }
        let dir_file = match ntfs.file(device, current_record) {
            Ok(file) => file,
            Err(_) => continue,
        };
        let index = match dir_file.directory_index(device) {
            Ok(i) => i,
            Err(_) => continue,
        };
        let mut entries = index.entries();
        let mut seen_records = HashSet::<u64>::new();
        while let Some(entry_result) = entries.next(device) {
            let entry = match entry_result {
                Ok(e) => e,
                Err(_) => continue,
            };
            let name = match fsx::ntfs::best_filename(&entry) {
                Some(n) => n,
                None => continue,
            };
            if name == "." || name == ".." {
                continue;
            }
            let child_record = entry.file_reference().file_record_number();
            if !seen_records.insert(child_record) {
                continue;
            }
            let child_file = match ntfs.file(device, child_record) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let child_is_dir = child_file.is_directory();
            let child_is_reparse = fsx::ntfs::is_reparse_point(&child_file, device);
            if child_is_dir && !child_is_reparse {
                stack.push(child_record);
            } else if !child_is_reparse {
                total_size = total_size.saturating_add(ntfs_file_logical_size(&child_file, device));
                if count_files {
                    total_files = total_files.saturating_add(1);
                }
            }
        }
    }
    (total_size, total_files)
}

pub(crate) fn get_dir_stats_ntfs_mft(path: &Path, count_files: bool) -> io::Result<(u64, u64)> {
    let canonical_base = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mount = detect_mount_info(&canonical_base)
        .ok_or_else(|| io::Error::other("mount detection failed"))?;
    if !NTFS_FS_TYPES.iter().any(|t| mount.fs_type == *t) {
        return Err(io::Error::other("not ntfs"));
    }
    let mut device = fs::File::open(&mount.device)?;
    let ntfs = ntfs::Ntfs::new(&mut device).map_err(|err| io::Error::other(err.to_string()))?;
    let root_dir = ntfs
        .root_directory(&mut device)
        .map_err(|err| io::Error::other(err.to_string()))?;
    let root_record = root_dir.file_record_number();
    let rel_path = canonical_base
        .strip_prefix(&mount.mount_point)
        .unwrap_or(Path::new(""));
    let base_record = ntfs_find_subdir_record(&ntfs, &mut device, root_record, rel_path)
        .ok_or_else(|| io::Error::other("base directory not found in mft"))?;
    Ok(ntfs_scan_subtree_record(
        &ntfs,
        &mut device,
        base_record,
        count_files,
    ))
}

pub(crate) fn get_dir_stats_walk(path: &Path, count_files: bool) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    for entry_res in WalkDir::new(path).follow_links(false) {
        let Ok(entry) = entry_res else { continue };
        let file_type = entry.file_type();
        if !file_type.is_file() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            bytes = bytes.saturating_add(meta.len());
        }
        if count_files {
            files = files.saturating_add(1);
        }
    }
    if bytes == u64::MAX || files == u64::MAX {
        eprintln!("unearth: warning: filesystem aggregate overflowed u64 and was saturated");
    }
    (bytes, files)
}

pub(crate) fn get_dir_stats_native(path: &Path, count_files: bool) -> (u64, u64) {
    let ntfs_debug = env::var_os("UNEARTH_NTFS_DEBUG").is_some();
    match get_dir_stats_ntfs_mft(path, count_files) {
        Ok(stats) => {
            if ntfs_debug {
                eprintln!("unearth: NTFS MFT fast path enabled for {}", path.display());
            }
            stats
        }
        Err(err) => {
            if ntfs_debug
                && detect_mount_info(path)
                    .as_ref()
                    .map(|m| NTFS_FS_TYPES.iter().any(|t| m.fs_type == *t))
                    .unwrap_or(false)
            {
                eprintln!(
                    "unearth: NTFS MFT fast path unavailable for {}: {}",
                    path.display(),
                    err
                );
            }
            get_dir_stats_walk(path, count_files)
        }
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

pub(crate) fn should_skip_root_size_tree(path: &str) -> bool {
    let normalized = normalize_dir_key(path);
    ROOT_SIZE_SKIP_TREES
        .iter()
        .any(|prefix| normalized == *prefix || normalized.starts_with(&format!("{}/", prefix)))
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
    // Only NVMe benefits from raising the live traversal budget to the media cap.
    let budget = if kind == fsx::storage::StorageKind::Nvme {
        available
    } else {
        default.min(available)
    };
    kind.scan_threads(budget)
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
        assert_eq!(live_workers(Nvme, default, 32), 16);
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
    use super::{walk_fast, walk_rayon_worker};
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
            walk_fast(
                root,
                &Regex::new(".*").unwrap(),
                true,
                &sender,
                false,
                false,
                false,
                false,
                None,
                false,
                true,
                false,
                &stop_worker,
                &LiveScanStatus::default(),
            );
        });
        assert!(cancel_after_first_batch(receiver, stop, worker) <= 1024);

        let root = fixture.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = stop.clone();
        let (sender, receiver) = bounded(1);
        let worker = std::thread::spawn(move || {
            let options = parse_args_from(["--live".into(), "*".into()]).unwrap();
            walk_rayon_worker(
                root,
                &Regex::new(".*").unwrap(),
                true,
                &sender,
                &options,
                None,
                false,
                false,
                false,
                true,
                &stop_worker,
                &LiveScanStatus::default(),
            );
        });
        assert!(cancel_after_first_batch(receiver, stop, worker) <= 512);
    }
}
