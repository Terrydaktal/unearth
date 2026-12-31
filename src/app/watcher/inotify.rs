use super::*;

#[cfg(target_os = "linux")]
pub(super) fn start_inotify(
    roots: &[RootState],
    opts: &Options,
) -> Result<(EventReceiver, InitialScans), String> {
    let mounted = mount_snapshot(roots)?;
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let mut watcher = InotifyWatcher {
        /* attribute notifications share the directory event stream */
        fd,
        roots: roots.to_vec(),
        paths: HashMap::new(),
        path_to_wd: BTreeMap::new(),
        links: link_guards::LinkGuards::new(),
        pending_moves: HashMap::new(),
        pending_self_moves: HashMap::new(),
        recently_rebased: HashMap::new(),
        mounted,
        last_mount_check: std::time::Instant::now(),
    };
    let mut scans = HashMap::new();
    for root in roots {
        if WATCH_STOP.load(Ordering::Relaxed) {
            return Err("watcher interrupted during initial watch scan".to_string());
        }
        match watcher.add_recursive_collect(&root.path) {
            Ok(entries) => {
                scans.insert(root.key.clone(), entries);
            }
            Err(error) => {
                return Err(error);
            }
        }
    }
    for root in roots {
        if let Some(entries) = scans.get_mut(&root.key) {
            let threads = scan_threads_for_root(opts, &root.path, opts.threads_override);
            populate_scanned_index_metadata_cancellable(entries, threads, Some(&WATCH_STOP))?;
        }
    }
    if WATCH_STOP.load(Ordering::Relaxed) {
        return Err("watcher interrupted during initial metadata scan".to_string());
    }
    let (tx, rx) = event_queue(WATCH_CHANNEL_CAPACITY);
    thread::Builder::new()
        .name("unearth-inotify".to_string())
        .spawn(move || {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| watcher.run(tx)))
            {
                eprintln!(
                    "unearth: inotify backend panicked: {}",
                    panic_text(&payload)
                );
            }
        })
        .map_err(|e| e.to_string())?;
    Ok((rx, scans))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn start_inotify(
    _roots: &[RootState],
    _opts: &Options,
) -> Result<(EventReceiver, InitialScans), String> {
    Err("inotify is only available on Linux".to_string())
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(super) struct PendingMove {
    pub(super) path: PathBuf,
    pub(super) is_dir: bool,
    pub(super) seen_at: std::time::Instant,
}

#[cfg(target_os = "linux")]
pub(super) struct InotifyWatcher {
    pub(super) fd: RawFd,
    pub(super) roots: Vec<RootState>,
    pub(super) paths: HashMap<i32, Arc<Path>>,
    pub(super) path_to_wd: BTreeMap<Arc<Path>, i32>,
    pub(super) links: link_guards::LinkGuards,
    pub(super) pending_moves: HashMap<u32, PendingMove>,
    pub(super) pending_self_moves: HashMap<i32, (PathBuf, std::time::Instant)>,
    pub(super) recently_rebased: HashMap<i32, std::time::Instant>,
    pub(super) mounted: BTreeMap<PathBuf, u64>,
    pub(super) last_mount_check: std::time::Instant,
}

#[cfg(target_os = "linux")]
pub(super) fn wait_for_backend_event(fd: RawFd) -> Result<(), std::io::Error> {
    let timeout_ms = WATCH_BACKEND_WAIT.as_millis().min(i32::MAX as u128) as i32;
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if result >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "linux")]
impl InotifyWatcher {
    fn expire_pending_moves(&mut self, tx: &EventSender) -> Result<(), String> {
        let now = std::time::Instant::now();
        let expired: Vec<u32> = self
            .pending_moves
            .iter()
            .filter_map(|(cookie, pending)| {
                (now.duration_since(pending.seen_at) >= PENDING_MOVE_TIMEOUT).then_some(*cookie)
            })
            .collect();
        for cookie in expired {
            if let Some(pending) = self.pending_moves.remove(&cookie) {
                // The cookie identifies an old move, not the current occupant.
                // Rebuild coverage before enumerating a replacement directory.
                if pending.is_dir {
                    self.remove_watches_below(&pending.path);
                }
                let directory = match fs::symlink_metadata(&pending.path) {
                    Ok(m) if m.is_dir() => {
                        self.add_recursive(&pending.path)?;
                        true
                    }
                    Ok(_) => false,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => pending.is_dir,
                    Err(err) => return Err(err.to_string()),
                };
                let _ = tx.send(event(
                    Action::Reconcile,
                    pending.path,
                    directory,
                    "inotify",
                    Actor::unknown(),
                ));
            }
        }
        let expired_self_moves: Vec<i32> = self
            .pending_self_moves
            .iter()
            .filter_map(|(wd, (_, seen_at))| {
                (now.duration_since(*seen_at) >= PENDING_MOVE_TIMEOUT).then_some(*wd)
            })
            .collect();
        for wd in expired_self_moves {
            if let Some((path, _)) = self.pending_self_moves.remove(&wd) {
                let _ = tx.send(event(
                    Action::Overflow,
                    path,
                    true,
                    "inotify",
                    Actor::unknown(),
                ));
            }
        }
        self.recently_rebased
            .retain(|_, seen_at| now.duration_since(*seen_at) < PENDING_MOVE_TIMEOUT);
        Ok(())
    }

    fn add_watch(&mut self, path: &Path) -> Result<Option<i32>, String> {
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("cannot watch path containing NUL: {}", path.display()))?;
        let mask = libc::IN_CREATE
            | libc::IN_ONLYDIR
            | libc::IN_DONT_FOLLOW
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_MODIFY
            | libc::IN_CLOSE_WRITE
            | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_UNMOUNT
            | libc::IN_Q_OVERFLOW
            | libc::IN_IGNORED;
        let wd = unsafe { libc::inotify_add_watch(self.fd, name.as_ptr(), mask) };
        if wd < 0 {
            let error = std::io::Error::last_os_error();
            if transient_watch_path_error(&error) {
                return Ok(None);
            }
            if error.raw_os_error() == Some(libc::ENOSPC) && self.links.active() {
                self.release_guards();
                return self.add_watch(path);
            }
            if error.raw_os_error() == Some(libc::ENOSPC) {
                return Err(
                    "inotify watch limit reached; use a privileged fanotify watcher or raise fs.inotify.max_user_watches"
                        .to_string(),
                );
            }
            return Err(format!(
                "cannot add inotify watch for {}: {}",
                path.display(),
                error
            ));
        }
        self.links.forget(wd);
        let shared_path = Arc::<Path>::from(path);
        if let Some(previous_path) = self.paths.insert(wd, Arc::clone(&shared_path)) {
            if previous_path.as_ref() != path {
                self.path_to_wd.remove(&previous_path);
            }
        }
        if let Some(previous_wd) = self.path_to_wd.insert(shared_path, wd) {
            if previous_wd != wd {
                self.paths.remove(&previous_wd);
                self.release_children(previous_wd);
                self.pending_self_moves.remove(&previous_wd);
                self.recently_rebased.remove(&previous_wd);
                unsafe {
                    libc::inotify_rm_watch(self.fd, previous_wd);
                }
            }
        }
        Ok(Some(wd))
    }

    fn add_recursive(&mut self, root: &Path) -> Result<(), String> {
        self.walk_recursive(root, false, None, None).map(|_| ())
    }

    fn add_recursive_collect(&mut self, root: &Path) -> Result<Vec<ScannedIndexEntry>, String> {
        self.walk_recursive(root, true, Some(&WATCH_STOP), None)
            .map(|entries| entries.expect("unbounded initial scan is retained"))
    }

    fn add_recursive_snapshot(
        &mut self,
        root: &Path,
    ) -> Result<Option<Vec<ScannedIndexEntry>>, String> {
        self.walk_recursive(root, true, Some(&WATCH_STOP), Some(WATCH_SNAPSHOT_BYTES))
    }

    pub(super) fn walk_recursive(
        &mut self,
        root: &Path,
        collect_entries: bool,
        cancel: Option<&AtomicBool>,
        limit: Option<usize>,
    ) -> Result<Option<Vec<ScannedIndexEntry>>, String> {
        use fsx::scan::{
            walk::{read_names, Action as WalkAction},
            SymlinkMode,
        };
        let mut scanned = collect_entries.then(Vec::new);
        // Roots are disjoint. No descendant can change owner during this
        // physical walk, including when a move requires a subtree snapshot.
        let Some(owner) = matching_root(&self.roots, root) else {
            return Ok(scanned);
        };
        let require_root = owner.path == root;
        let root_key = owner.key.clone();
        if is_root_index_excluded_path(&root_key, &normalize_index_dir(root)) {
            return Ok(scanned);
        }
        let mut path_bytes = 0usize;
        // Failed attempts (e.g. unreadable files) must not turn a bounded
        // optimization into one extra system call per file on huge roots.
        let mut guard_attempts = self.links.available();
        let mut pending = vec![root.to_owned()];
        while let Some(directory) = pending.pop() {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("watcher interrupted during initial watch scan".to_string());
            }
            // Install coverage before enumerating children. Anything created
            // after read_dir begins is then either scanned or queued by inotify.
            let Some(parent) = self.add_watch(&directory)? else {
                // A child recreated after this failed lookup generates a
                // parent event. A missing configured root has no such parent.
                if require_root && directory == root {
                    return Err(format!("watch root disappeared: {}", root.display()));
                }
                continue;
            };
            let result = read_names(&directory, SymlinkMode::DoNotFollow, |child| {
                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return Ok(WalkAction::Prune);
                }
                let path = child.path();
                let path_key = normalize_index_dir(&path);
                if is_root_index_excluded_path(&root_key, &path_key) {
                    return Ok(WalkAction::Skip);
                }
                let file_type = match child.resolved_kind() {
                    Ok(ty) => ty,
                    Err(error) if transient_watch_path_error(&error) => {
                        return Ok(WalkAction::Skip)
                    }
                    Err(error) => return Err(error),
                };
                if file_type.is_dir() {
                    pending.push(path);
                } else if guard_attempts != 0 && file_type.is_file() {
                    guard_attempts -= 1;
                    self.guard_file(parent, &path);
                }
                if let Some(entries) = scanned.as_mut() {
                    path_bytes = path_bytes.saturating_add(path_key.capacity());
                    entries.push(ScannedIndexEntry {
                        path: path_key,
                        kind: index_kind(file_type),
                        metadata: IndexMetadata::new([None, None, None, None, None, None, None]),
                    });
                    if limit.is_some_and(|limit| {
                        path_bytes.saturating_add(
                            entries
                                .capacity()
                                .saturating_mul(std::mem::size_of::<ScannedIndexEntry>()),
                        ) > limit
                    }) {
                        // Continue installing all watches, but do not publish a
                        // truncated scan as if it described the whole subtree.
                        scanned = None;
                    }
                }
                Ok(WalkAction::Visit)
            });
            match result {
                Ok(true) => {}
                Ok(false) => return Err("watcher interrupted during initial watch scan".into()),
                Err(error)
                    if transient_watch_path_error(&error)
                        && !(require_root && directory == root) =>
                {
                    continue
                }
                Err(error) => return Err(format!("cannot read {}: {error}", directory.display())),
            }
        }
        Ok(scanned)
    }

    pub(super) fn remove_watches_below(&mut self, path: &Path) {
        let doomed: Vec<i32> = self.watches_below(path).map(|(_, wd)| *wd).collect();
        for wd in doomed {
            self.pending_self_moves.remove(&wd);
            self.recently_rebased.remove(&wd);
            if let Some(watched) = self.paths.remove(&wd) {
                self.release_children(wd);
                self.path_to_wd.remove(&watched);
            }
            unsafe {
                libc::inotify_rm_watch(self.fd, wd);
            }
        }
    }

    fn watches_below<'a>(
        &'a self,
        root: &'a Path,
    ) -> impl Iterator<Item = (&'a Arc<Path>, &'a i32)> {
        // Path's order is component-wise. Children form one contiguous run,
        // including Unix names that are not Unicode.
        self.path_to_wd
            .range::<Path, _>((std::ops::Bound::Included(root), std::ops::Bound::Unbounded))
            .take_while(move |(path, _)| path.starts_with(root))
    }

    pub(super) fn update_watches_after_move(&mut self, old: &Path, new: &Path) -> bool {
        let moved: Vec<(i32, Arc<Path>, Arc<Path>)> = self
            .watches_below(old)
            .filter_map(|(path, wd)| {
                path.strip_prefix(old)
                    .ok()
                    .map(|suffix| (*wd, Arc::clone(path), Arc::<Path>::from(new.join(suffix))))
            })
            .collect();
        let had_watch_coverage = !moved.is_empty();
        let now = std::time::Instant::now();
        for (wd, old_path, new_path) in moved {
            self.pending_self_moves.remove(&wd);
            self.recently_rebased.insert(wd, now);
            self.path_to_wd.remove(&old_path);
            self.path_to_wd.insert(Arc::clone(&new_path), wd);
            self.paths.insert(wd, new_path);
        }
        had_watch_coverage
    }

    fn poll_mounts(&mut self, tx: &EventSender) -> Result<(), String> {
        if self.last_mount_check.elapsed() < WATCH_MOUNT_CHECK_INTERVAL {
            return Ok(());
        }
        let mut current = mount_snapshot(&self.roots)?;
        let removed: Vec<_> = self
            .mounted
            .iter()
            .filter(|(path, old)| current.get(*path) != Some(*old))
            .map(|(path, _)| path.clone())
            .collect();
        // Drop old descriptors first. Reinstalling before removal would
        // immediately discard the new watches on a same-path remount.
        for mount in &removed {
            self.remove_watches_below(mount);
            let _ = tx.send(event(
                Action::Overflow,
                mount.clone(),
                true,
                "inotify",
                Actor::unknown(),
            ));
        }
        let added: Vec<_> = current
            .iter()
            .filter(|(path, id)| {
                self.mounted.get(*path) != Some(*id)
                    || removed.iter().any(|old| path.starts_with(old))
            })
            .map(|(path, _)| path.clone())
            .collect();
        for mount in added {
            match self.add_recursive_snapshot(&mount) {
                Ok(entries) => {
                    let mut reconcile = event(
                        Action::Reconcile,
                        mount.clone(),
                        true,
                        "inotify",
                        Actor::unknown(),
                    );
                    reconcile.scanned_entries = entries.map(Arc::new);
                    let _ = tx.send(reconcile);
                }
                Err(error) => {
                    self.remove_watches_below(&mount);
                    current.remove(&mount);
                    let _ = tx.send(event(
                        Action::Overflow,
                        mount.clone(),
                        true,
                        "inotify",
                        Actor::unknown(),
                    ));
                    eprintln!(
                        "unearth: cannot watch newly mounted {}; will retry: {error}",
                        mount.display()
                    );
                }
            }
        }
        self.mounted = current;
        self.last_mount_check = std::time::Instant::now();
        Ok(())
    }

    pub(super) fn run(mut self, tx: EventSender) {
        let mut buffer = vec![0u8; 1024 * 1024];
        'watch: loop {
            if let Err(error) = self.expire_pending_moves(&tx) {
                let _ = tx.send(event(
                    Action::Overflow,
                    PathBuf::from("/"),
                    true,
                    "inotify",
                    Actor::unknown(),
                ));
                eprintln!("unearth: cannot restore directory after move: {error}");
                break 'watch;
            }
            if let Err(error) = self.poll_mounts(&tx) {
                let _ = tx.send(event(
                    Action::Overflow,
                    PathBuf::from("/"),
                    true,
                    "inotify",
                    Actor::unknown(),
                ));
                eprintln!("unearth: inotify mount coverage failed: {error}");
                break;
            }
            let read = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if read < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    if let Err(error) = wait_for_backend_event(self.fd) {
                        let _ = tx.send(event(
                            Action::Overflow,
                            PathBuf::from("/"),
                            true,
                            "inotify",
                            Actor::unknown(),
                        ));
                        eprintln!("unearth: inotify wait failed: {error}");
                        break;
                    }
                    continue;
                }
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = tx.send(event(
                    Action::Overflow,
                    PathBuf::from("/"),
                    true,
                    "inotify",
                    Actor::unknown(),
                ));
                break;
            }
            if read == 0 {
                break;
            }
            let mut offset = 0usize;
            while offset + 16 <= read as usize {
                let wd = i32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap());
                let mask = u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let cookie =
                    u32::from_ne_bytes(buffer[offset + 8..offset + 12].try_into().unwrap());
                let len = u32::from_ne_bytes(buffer[offset + 12..offset + 16].try_into().unwrap())
                    as usize;
                let record_len = 16usize.saturating_add(len);
                if offset + record_len > read as usize {
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "inotify",
                        Actor::unknown(),
                    ));
                    break;
                }
                let base = self.paths.get(&wd).cloned();
                // Nearly all traffic is from directory descriptors. Avoid
                // looking in both optional guard maps on every write.
                if base.is_none() && self.handle_guard(wd, mask, &tx) {
                    offset += record_len;
                    continue;
                }
                if mask & libc::IN_IGNORED != 0 {
                    self.pending_self_moves.remove(&wd);
                    self.recently_rebased.remove(&wd);
                    if let Some(ignored) = self.paths.remove(&wd) {
                        self.release_children(wd);
                        self.path_to_wd.remove(&ignored);
                    }
                }
                let name = buffer[offset + 16..offset + record_len]
                    .split(|byte| *byte == 0)
                    .next()
                    .unwrap_or_default();
                let path = base.map(|base| {
                    if name.is_empty() {
                        base.to_path_buf()
                    } else {
                        base.join(OsStr::from_bytes(name))
                    }
                });
                if mask & libc::IN_Q_OVERFLOW != 0 {
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "inotify",
                        Actor::unknown(),
                    ));
                    let roots = self.roots.clone();
                    for root in roots {
                        if let Err(error) = self.add_recursive(&root.path) {
                            eprintln!(
                                "unearth: cannot restore watch coverage after queue overflow: {error}"
                            );
                            break 'watch;
                        }
                    }
                    // The first recovery marks the index dirty while watches are
                    // rebuilt; this second one closes the reconstruction window.
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "inotify",
                        Actor::unknown(),
                    ));
                    offset += record_len;
                    continue;
                }
                let actionable_mask = libc::IN_CREATE
                    | libc::IN_DELETE
                    | libc::IN_MOVED_FROM
                    | libc::IN_MOVED_TO
                    | libc::IN_MODIFY
                    | libc::IN_CLOSE_WRITE
                    | libc::IN_ATTRIB
                    | libc::IN_DELETE_SELF
                    | libc::IN_MOVE_SELF
                    | libc::IN_UNMOUNT;
                if mask & libc::IN_IGNORED != 0 && mask & actionable_mask == 0 {
                    if let Some(path) = path.as_deref() {
                        if path.is_dir() {
                            if let Err(error) = self.add_recursive(path) {
                                let _ = tx.send(event(
                                    Action::Overflow,
                                    path.to_path_buf(),
                                    true,
                                    "inotify",
                                    Actor::unknown(),
                                ));
                                eprintln!(
                                    "unearth: cannot restore unexpectedly removed watch for {}: {error}",
                                    path.display()
                                );
                                break 'watch;
                            }
                        }
                        let _ = tx.send(event(
                            Action::Reconcile,
                            path.to_path_buf(),
                            true,
                            "inotify",
                            Actor::unknown(),
                        ));
                    }
                    offset += record_len;
                    continue;
                }
                let Some(path) = path else {
                    if mask & actionable_mask != 0 {
                        let _ = tx.send(event(
                            Action::Overflow,
                            PathBuf::from("/"),
                            true,
                            "inotify",
                            Actor::unknown(),
                        ));
                    }
                    offset += record_len;
                    continue;
                };
                let is_dir = mask & libc::IN_ISDIR != 0;
                if !is_dir {
                    if mask & (libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO) != 0 {
                        self.release_name(wd, OsStr::from_bytes(name));
                    }
                    if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                        self.guard_file(wd, &path);
                    }
                }
                if mask & (libc::IN_UNMOUNT | libc::IN_DELETE_SELF) != 0 {
                    let _ = tx.send(event(
                        Action::Overflow,
                        path,
                        true,
                        "inotify",
                        Actor::unknown(),
                    ));
                } else if mask & libc::IN_MOVE_SELF != 0 {
                    if self.recently_rebased.remove(&wd).is_none() {
                        self.pending_self_moves
                            .insert(wd, (path, std::time::Instant::now()));
                    }
                } else if mask & libc::IN_MOVED_FROM != 0 {
                    if cookie != 0 {
                        self.pending_moves.insert(
                            cookie,
                            PendingMove {
                                path,
                                is_dir,
                                seen_at: std::time::Instant::now(),
                            },
                        );
                    } else {
                        let _ = tx.send(event(
                            Action::Remove,
                            path,
                            is_dir,
                            "inotify",
                            Actor::unknown(),
                        ));
                    }
                } else if mask & libc::IN_MOVED_TO != 0 {
                    if let Some(old) = self.pending_moves.remove(&cookie) {
                        let destination_is_watched =
                            matching_root(&self.roots, &path).is_some_and(|root| {
                                !is_root_index_excluded_path(&root.key, &normalize_index_dir(&path))
                            });
                        if destination_is_watched {
                            let watch_coverage_rebased =
                                self.update_watches_after_move(&old.path, &path);
                            if (is_dir || old.is_dir) && !watch_coverage_rebased {
                                if let Err(error) = self.add_recursive(&path) {
                                    let _ = tx.send(event(
                                        Action::Overflow,
                                        path.clone(),
                                        true,
                                        "inotify",
                                        Actor::unknown(),
                                    ));
                                    eprintln!(
                                        "unearth: cannot cover moved directory {}: {error}",
                                        path.display()
                                    );
                                    break 'watch;
                                }
                            }
                        } else if old.is_dir {
                            self.remove_watches_below(&old.path);
                        }
                        let mut moved = event(
                            Action::Move,
                            path.clone(),
                            is_dir || old.is_dir,
                            "inotify",
                            Actor::unknown(),
                        );
                        moved.old_path = Some(old.path);
                        let _ = tx.send(moved);
                    } else {
                        if is_dir {
                            let entries = match self.add_recursive_snapshot(&path) {
                                Ok(entries) => entries,
                                Err(error) => {
                                    let _ = tx.send(event(
                                        Action::Overflow,
                                        path.clone(),
                                        true,
                                        "inotify",
                                        Actor::unknown(),
                                    ));
                                    eprintln!(
                                        "unearth: cannot watch moved-in {}: {error}",
                                        path.display()
                                    );
                                    break 'watch;
                                }
                            };
                            let mut reconcile = event(
                                Action::Reconcile,
                                path.clone(),
                                true,
                                "inotify",
                                Actor::unknown(),
                            );
                            reconcile.scanned_entries = entries.map(Arc::new);
                            let _ = tx.send(reconcile);
                        } else {
                            let _ = tx.send(event(
                                Action::Reconcile,
                                path.clone(),
                                is_dir,
                                "inotify",
                                Actor::unknown(),
                            ));
                        }
                        if !is_dir {
                            let _ = tx.send(event(
                                Action::Upsert,
                                path,
                                is_dir,
                                "inotify",
                                Actor::unknown(),
                            ));
                        }
                    }
                } else if mask & libc::IN_CREATE != 0 {
                    if is_dir {
                        let entries = match self.add_recursive_snapshot(&path) {
                            Ok(entries) => entries,
                            Err(error) => {
                                let _ = tx.send(event(
                                    Action::Overflow,
                                    path.clone(),
                                    true,
                                    "inotify",
                                    Actor::unknown(),
                                ));
                                eprintln!(
                                    "unearth: cannot watch new directory {}: {error}",
                                    path.display()
                                );
                                break 'watch;
                            }
                        };
                        // The watch walk also discovers the initial subtree. Reuse
                        // those entries during reconciliation instead of walking it
                        // a second time; later child events invalidate this snapshot.
                        let mut reconcile = event(
                            Action::Reconcile,
                            path.clone(),
                            true,
                            "inotify",
                            Actor::unknown(),
                        );
                        reconcile.scanned_entries = entries.map(Arc::new);
                        let _ = tx.send(reconcile);
                    }
                    if !is_dir {
                        let _ = tx.send(event(
                            Action::Upsert,
                            path,
                            is_dir,
                            "inotify",
                            Actor::unknown(),
                        ));
                    }
                } else if mask & libc::IN_DELETE != 0 {
                    if is_dir {
                        self.remove_watches_below(&path);
                    }
                    let _ = tx.send(event(
                        Action::Remove,
                        path,
                        is_dir,
                        "inotify",
                        Actor::unknown(),
                    ));
                } else if mask & (libc::IN_MODIFY | libc::IN_CLOSE_WRITE) != 0 {
                    let mut changed =
                        event(Action::Upsert, path, is_dir, "inotify", Actor::unknown());
                    changed.event_kind = EVENT_MODIFY;
                    let _ = tx.send(changed);
                } else if mask & libc::IN_ATTRIB != 0 {
                    if is_dir {
                        if let Err(error) = self.add_recursive(&path) {
                            let _ = tx.send(event(
                                Action::Overflow,
                                path.clone(),
                                true,
                                "inotify",
                                Actor::unknown(),
                            ));
                            eprintln!(
                                "unearth: cannot restore directory coverage for {}: {error}",
                                path.display()
                            );
                            break 'watch;
                        }
                    }
                    let mut changed =
                        event(Action::Upsert, path, is_dir, "inotify", Actor::unknown());
                    changed.event_kind = EVENT_ATTRIB;
                    let _ = tx.send(changed);
                }
                offset += record_len;
            }
        }
        let fd = self.fd;
        self.fd = -1;
        unsafe {
            libc::close(fd);
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for InotifyWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}
