use super::*;

#[cfg(not(target_os = "linux"))]
pub(super) fn start_fanotify(_roots: &[RootState]) -> Result<(EventReceiver, String), String> {
    Err("fanotify is only available on Linux".to_string())
}

#[cfg(target_os = "linux")]
pub(super) fn start_fanotify(roots: &[RootState]) -> Result<(EventReceiver, String), String> {
    let mount_ids = mount_snapshot(roots)?;
    let flags = libc::FAN_CLOEXEC | libc::FAN_NONBLOCK | libc::FAN_REPORT_DFID_NAME;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_fanotify_init,
            flags as libc::c_uint,
            (libc::O_RDONLY | libc::O_LARGEFILE) as libc::c_uint,
        ) as i32
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let mut mounts: Vec<MountHandle> = Vec::new();
    let mut marked = HashSet::new();
    for mount in mount_ids.keys() {
        if !marked.insert(mount.clone()) {
            continue;
        }
        let c_path = match CString::new(mount.as_os_str().as_bytes()) {
            Ok(path) => path,
            Err(_) => {
                for handle in mounts {
                    unsafe {
                        libc::close(handle.fd);
                    }
                }
                unsafe {
                    libc::close(fd);
                }
                return Err(format!(
                    "cannot watch mount path containing NUL: {}",
                    mount.display()
                ));
            }
        };
        let result = unsafe {
            libc::syscall(
                libc::SYS_fanotify_mark,
                fd,
                (libc::FAN_MARK_ADD | libc::FAN_MARK_FILESYSTEM) as libc::c_uint,
                fanotify_event_mask() as libc::c_ulong,
                libc::AT_FDCWD,
                c_path.as_ptr(),
            ) as i32
        };
        if result < 0 {
            for handle in mounts {
                unsafe {
                    libc::close(handle.fd);
                }
            }
            unsafe {
                libc::close(fd);
            }
            return Err(format!(
                "cannot mark {}: {}",
                mount.display(),
                std::io::Error::last_os_error()
            ));
        }
        let open_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if open_fd >= 0 {
            mounts.push(MountHandle {
                fd: open_fd,
                path: mount.clone(),
            });
        } else {
            let error = std::io::Error::last_os_error();
            for handle in mounts {
                unsafe {
                    libc::close(handle.fd);
                }
            }
            unsafe {
                libc::close(fd);
            }
            return Err(format!(
                "cannot open marked mount {}: {error}",
                mount.display()
            ));
        }
    }
    if mounts.is_empty() {
        unsafe {
            libc::close(fd);
        }
        return Err("no fanotify mount could be opened".to_string());
    }
    let (tx, rx) = event_queue(WATCH_CHANNEL_CAPACITY);
    let roots = roots.to_vec();
    let watcher = FanotifyWatcher {
        fd,
        roots,
        mounts,
        marked,
        fsid_mounts: HashMap::new(),
        mount_ids,
    };
    thread::Builder::new()
        .name("unearth-fanotify".to_string())
        .spawn(move || {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| watcher.run(tx)))
            {
                eprintln!(
                    "unearth: fanotify backend panicked: {}",
                    panic_text(&payload)
                );
            }
        })
        .map_err(|e| e.to_string())?;
    Ok((rx, "fanotify".to_string()))
}

#[cfg(target_os = "linux")]
fn fanotify_event_mask() -> u64 {
    libc::FAN_CREATE
        | libc::FAN_DELETE
        | libc::FAN_MOVED_FROM
        | libc::FAN_MOVED_TO
        | libc::FAN_RENAME
        | libc::FAN_MODIFY
        | libc::FAN_CLOSE_WRITE
        | libc::FAN_ATTRIB
        | libc::FAN_FS_ERROR
        | libc::FAN_DELETE_SELF
        | libc::FAN_MOVE_SELF
        | libc::FAN_EVENT_ON_CHILD
        | libc::FAN_ONDIR
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct MountHandle {
    pub(super) fd: RawFd,
    pub(super) path: PathBuf,
}

#[cfg(target_os = "linux")]
struct FanotifyWatcher {
    pub(super) fd: RawFd,
    pub(super) roots: Vec<RootState>,
    pub(super) mounts: Vec<MountHandle>,
    pub(super) marked: HashSet<PathBuf>,
    pub(super) fsid_mounts: HashMap<[u8; 8], usize>,
    pub(super) mount_ids: BTreeMap<PathBuf, u64>,
}

#[cfg(target_os = "linux")]
impl FanotifyWatcher {
    fn add_new_mounts(&mut self, tx: &EventSender) -> Result<(), String> {
        let current_ids = mount_snapshot(&self.roots)?;
        let stale: Vec<PathBuf> = self
            .marked
            .iter()
            .filter(|mount| self.mount_ids.get(*mount) != current_ids.get(*mount))
            .cloned()
            .collect();
        for mount in stale {
            if let Ok(c_path) = CString::new(mount.as_os_str().as_bytes()) {
                unsafe {
                    libc::syscall(
                        libc::SYS_fanotify_mark,
                        self.fd,
                        (libc::FAN_MARK_REMOVE | libc::FAN_MARK_FILESYSTEM) as libc::c_uint,
                        fanotify_event_mask() as libc::c_ulong,
                        libc::AT_FDCWD,
                        c_path.as_ptr(),
                    );
                }
            }
            for handle in self.mounts.iter().filter(|handle| handle.path == mount) {
                unsafe {
                    libc::close(handle.fd);
                }
            }
            self.mounts.retain(|handle| handle.path != mount);
            self.marked.remove(&mount);
            self.fsid_mounts.clear();
            self.mount_ids.remove(&mount);
            let _ = tx.send(event(
                Action::Overflow,
                mount,
                true,
                "fanotify",
                Actor::unknown(),
            ));
        }
        for (mount, id) in current_ids {
            if self.marked.contains(&mount) && self.mount_ids.get(&mount) == Some(&id) {
                continue;
            }
            let c_path = match CString::new(mount.as_os_str().as_bytes()) {
                Ok(path) => path,
                Err(_) => {
                    let _ = tx.send(event(
                        Action::Overflow,
                        mount.clone(),
                        true,
                        "fanotify",
                        Actor::unknown(),
                    ));
                    eprintln!(
                        "unearth: cannot watch mount path containing NUL {}; will retry",
                        mount.display()
                    );
                    continue;
                }
            };
            let result = unsafe {
                libc::syscall(
                    libc::SYS_fanotify_mark,
                    self.fd,
                    (libc::FAN_MARK_ADD | libc::FAN_MARK_FILESYSTEM) as libc::c_uint,
                    fanotify_event_mask() as libc::c_ulong,
                    libc::AT_FDCWD,
                    c_path.as_ptr(),
                ) as i32
            };
            if result < 0 {
                let error = std::io::Error::last_os_error();
                let _ = tx.send(event(
                    Action::Overflow,
                    mount.clone(),
                    true,
                    "fanotify",
                    Actor::unknown(),
                ));
                eprintln!(
                    "unearth: cannot mark newly mounted {}; will retry: {error}",
                    mount.display()
                );
                continue;
            }
            let mount_fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if mount_fd >= 0 {
                self.marked.insert(mount.clone());
                self.mounts.push(MountHandle {
                    fd: mount_fd,
                    path: mount.clone(),
                });
                self.mount_ids.insert(mount.clone(), id);
                self.fsid_mounts.clear();
                let _ = tx.send(event(
                    Action::Reconcile,
                    mount,
                    true,
                    "fanotify",
                    Actor::unknown(),
                ));
            } else {
                let error = std::io::Error::last_os_error();
                unsafe {
                    libc::syscall(
                        libc::SYS_fanotify_mark,
                        self.fd,
                        (libc::FAN_MARK_REMOVE | libc::FAN_MARK_FILESYSTEM) as libc::c_uint,
                        fanotify_event_mask() as libc::c_ulong,
                        libc::AT_FDCWD,
                        c_path.as_ptr(),
                    );
                }
                let _ = tx.send(event(
                    Action::Overflow,
                    mount.clone(),
                    true,
                    "fanotify",
                    Actor::unknown(),
                ));
                eprintln!(
                    "unearth: cannot open newly mounted {}; will retry: {error}",
                    mount.display()
                );
            }
        }
        Ok(())
    }

    fn resolve_handle(&mut self, record: &[u8]) -> Option<PathBuf> {
        if record.len() < 20 {
            return None;
        }
        let fsid: [u8; 8] = record[4..12].try_into().ok()?;
        let bytes = u32::from_ne_bytes(record[12..16].try_into().ok()?) as usize;
        if record.len() < 20 + bytes {
            return None;
        }
        let mut handle = Vec::with_capacity(8 + bytes);
        handle.extend_from_slice(&(bytes as u32).to_ne_bytes());
        handle.extend_from_slice(&record[16..20]);
        handle.extend_from_slice(&record[20..20 + bytes]);
        let mut candidates = self
            .fsid_mounts
            .get(&fsid)
            .copied()
            .map(|index| vec![index])
            .unwrap_or_else(|| (0..self.mounts.len()).collect());
        candidates.retain(|index| *index < self.mounts.len());
        for index in candidates {
            let mount = &self.mounts[index];
            let handle_ptr = handle.as_mut_ptr().cast::<libc::file_handle>();
            let resolved = unsafe {
                libc::syscall(
                    libc::SYS_open_by_handle_at,
                    mount.fd,
                    handle_ptr,
                    (libc::O_PATH | libc::O_CLOEXEC) as libc::c_int,
                ) as i32
            };
            if resolved < 0 {
                continue;
            }
            let link = fs::read_link(format!("/proc/self/fd/{resolved}"));
            unsafe {
                libc::close(resolved);
            }
            if let Ok(path) = link {
                let path = PathBuf::from(path.to_string_lossy().trim_end_matches(" (deleted)"));
                self.fsid_mounts.insert(fsid, index);
                // Filesystem marks also deliver events outside the requested
                // logical roots. Return the resolved path so the consumer can
                // discard those events without treating them as corruption.
                return Some(path);
            }
        }
        None
    }

    fn parse_info_records(
        &mut self,
        data: &[u8],
    ) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
        if data.len() < 24 {
            return (None, None, None);
        }
        let metadata_len = u16::from_ne_bytes(data[6..8].try_into().unwrap()) as usize;
        if !(24..=data.len()).contains(&metadata_len) {
            return (None, None, None);
        }
        let mut offset = metadata_len;
        let mut target = None;
        let mut old = None;
        let mut new = None;
        while offset + 4 <= data.len() {
            let info_type = data[offset];
            let len = u16::from_ne_bytes(data[offset + 2..offset + 4].try_into().unwrap()) as usize;
            if len < 4 || offset + len > data.len() {
                break;
            }
            let record = &data[offset..offset + len];
            match info_type {
                libc::FAN_EVENT_INFO_TYPE_FID
                | libc::FAN_EVENT_INFO_TYPE_DFID_NAME
                | libc::FAN_EVENT_INFO_TYPE_DFID => {
                    let resolved = self.resolve_handle(record);
                    if info_type == libc::FAN_EVENT_INFO_TYPE_DFID_NAME && resolved.is_some() {
                        let bytes = u32::from_ne_bytes(record[12..16].try_into().unwrap()) as usize;
                        if record.len() > 20 + bytes {
                            let name = &record[20 + bytes..];
                            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
                            target = resolved.map(|parent| parent.join(OsStr::from_bytes(name)));
                        }
                    } else {
                        target = resolved;
                    }
                }
                libc::FAN_EVENT_INFO_TYPE_OLD_DFID_NAME => {
                    let resolved = self.resolve_handle(record);
                    if let Some(parent) = resolved {
                        let bytes = u32::from_ne_bytes(record[12..16].try_into().unwrap()) as usize;
                        if record.len() > 20 + bytes {
                            let name = &record[20 + bytes..];
                            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
                            old = Some(parent.join(OsStr::from_bytes(name)));
                        }
                    }
                }
                libc::FAN_EVENT_INFO_TYPE_NEW_DFID_NAME => {
                    let resolved = self.resolve_handle(record);
                    if let Some(parent) = resolved {
                        let bytes = u32::from_ne_bytes(record[12..16].try_into().unwrap()) as usize;
                        if record.len() > 20 + bytes {
                            let name = &record[20 + bytes..];
                            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
                            new = Some(parent.join(OsStr::from_bytes(name)));
                        }
                    }
                }
                _ => {}
            }
            let next = (offset + len + 7) & !7;
            if next <= offset {
                break;
            }
            offset = next;
        }
        (target, old, new)
    }

    pub(super) fn run(mut self, tx: EventSender) {
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut last_mount_check = std::time::Instant::now();
        'watch: loop {
            if last_mount_check.elapsed() >= WATCH_MOUNT_CHECK_INTERVAL {
                if let Err(error) = self.add_new_mounts(&tx) {
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "fanotify",
                        Actor::unknown(),
                    ));
                    eprintln!("unearth: fanotify mount coverage failed: {error}");
                    break;
                }
                last_mount_check = std::time::Instant::now();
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
                            "fanotify",
                            Actor::unknown(),
                        ));
                        eprintln!("unearth: fanotify wait failed: {error}");
                        break 'watch;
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
                    "fanotify",
                    Actor::unknown(),
                ));
                break;
            }
            if read == 0 {
                break;
            }
            let mut offset = 0usize;
            while offset + 24 <= read as usize {
                let event_len =
                    u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap()) as usize;
                if event_len < 24 || offset + event_len > read as usize {
                    let _ = tx.send(event(
                        Action::Overflow,
                        self.roots
                            .first()
                            .map(|root| root.path.clone())
                            .unwrap_or_else(|| PathBuf::from("/")),
                        true,
                        "fanotify",
                        Actor::unknown(),
                    ));
                    break;
                }
                let metadata_version = u8::from_ne_bytes([buffer[offset + 4]]);
                let metadata_len =
                    u16::from_ne_bytes(buffer[offset + 6..offset + 8].try_into().unwrap()) as usize;
                if metadata_version != libc::FANOTIFY_METADATA_VERSION
                    || metadata_len < 24
                    || metadata_len > event_len
                {
                    let _ = tx.send(event(
                        Action::Overflow,
                        self.roots
                            .first()
                            .map(|root| root.path.clone())
                            .unwrap_or_else(|| PathBuf::from("/")),
                        true,
                        "fanotify",
                        Actor::unknown(),
                    ));
                    offset += event_len;
                    continue;
                }
                let mask = u64::from_ne_bytes(buffer[offset + 8..offset + 16].try_into().unwrap());
                let pid = i32::from_ne_bytes(buffer[offset + 20..offset + 24].try_into().unwrap());
                if mask & (libc::FAN_Q_OVERFLOW | libc::FAN_FS_ERROR) != 0 {
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "fanotify",
                        classify_actor(pid),
                    ));
                    if let Err(error) = self.add_new_mounts(&tx) {
                        eprintln!(
                            "unearth: cannot restore fanotify coverage after overflow: {error}"
                        );
                        break 'watch;
                    }
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "fanotify",
                        classify_actor(pid),
                    ));
                    offset += event_len;
                    continue;
                }
                let payload = &buffer[offset..offset + event_len];
                let actor = classify_actor(pid);
                let (target, old, new) = self.parse_info_records(payload);
                let is_dir = mask & libc::FAN_ONDIR != 0;
                let has_move =
                    mask & (libc::FAN_MOVED_FROM | libc::FAN_MOVED_TO | libc::FAN_RENAME) != 0;
                if has_move {
                    match (old, new) {
                        (Some(old), Some(new)) => {
                            let mut moved = event(Action::Move, new, is_dir, "fanotify", actor);
                            moved.old_path = Some(old);
                            let _ = tx.send(moved);
                        }
                        (Some(old), None) => {
                            let _ = tx.send(event(Action::Remove, old, is_dir, "fanotify", actor));
                        }
                        (None, Some(new)) => {
                            let _ =
                                tx.send(event(Action::Reconcile, new, is_dir, "fanotify", actor));
                        }
                        (None, None) => {
                            if let Some(path) = target {
                                let action = if mask & libc::FAN_MOVED_FROM != 0 {
                                    Action::Remove
                                } else if is_dir {
                                    Action::Reconcile
                                } else {
                                    Action::Upsert
                                };
                                let _ = tx.send(event(action, path, is_dir, "fanotify", actor));
                            } else {
                                let _ = tx.send(event(
                                    Action::Overflow,
                                    self.roots
                                        .first()
                                        .map(|root| root.path.clone())
                                        .unwrap_or_else(|| PathBuf::from("/")),
                                    true,
                                    "fanotify",
                                    actor,
                                ));
                            }
                        }
                    }
                } else if let Some(path) = target {
                    let action = if mask & (libc::FAN_DELETE | libc::FAN_DELETE_SELF) != 0 {
                        Action::Remove
                    } else if mask
                        & (libc::FAN_CREATE
                            | libc::FAN_CLOSE_WRITE
                            | libc::FAN_MODIFY
                            | libc::FAN_ATTRIB)
                        != 0
                    {
                        Action::Upsert
                    } else {
                        Action::Reconcile
                    };
                    let mut changed = event(action, path, is_dir, "fanotify", actor);
                    changed.event_kind = if mask & (libc::FAN_DELETE | libc::FAN_DELETE_SELF) != 0 {
                        EVENT_DELETE
                    } else if mask & (libc::FAN_MODIFY | libc::FAN_CLOSE_WRITE) != 0 {
                        EVENT_MODIFY
                    } else if mask & libc::FAN_ATTRIB != 0 {
                        EVENT_ATTRIB
                    } else {
                        EVENT_CREATE
                    };
                    let _ = tx.send(changed);
                } else {
                    let _ = tx.send(event(
                        Action::Overflow,
                        PathBuf::from("/"),
                        true,
                        "fanotify",
                        actor,
                    ));
                }
                offset += event_len;
            }
        }
        for mount in self.mounts.drain(..) {
            unsafe {
                libc::close(mount.fd);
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
impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        for mount in self.mounts.drain(..) {
            unsafe {
                libc::close(mount.fd);
            }
        }
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}
