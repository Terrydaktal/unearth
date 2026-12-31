//! Supplement directory watches with a bounded number of link-count notifications.
//! An external link(2) does not deliver an event to the original parent.
//! Store parent descriptors rather than full paths; ordinary subtree moves
//! then rebase names automatically through the directory descriptor map.
use super::*;
type GuardName = (i32, Arc<OsStr>);

#[derive(Default)]
pub(super) struct LinkGuards {
    names: HashMap<i32, HashSet<GuardName>>,
    // Recycle slots immediately on moves, name replacement and subtree
    // removal. Never keep sampling the old path after a name was reused.
    children: HashMap<i32, HashMap<Arc<OsStr>, i32>>,
    retiring: HashSet<i32>,
    used: usize,
    limit: usize,
}

impl LinkGuards {
    pub(super) fn new() -> Self {
        // Leave at least 63/64 of the kernel quota for ordinary recursive
        // watches and other applications. Never mark millions of files.
        let budget = fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(8192);
        Self {
            limit: (budget / 64).min(8192),
            ..Self::default()
        }
    }

    pub(super) fn active(&self) -> bool {
        self.used != 0
    }

    pub(super) fn available(&self) -> usize {
        self.limit.saturating_sub(self.used)
    }

    pub(super) fn forget(&mut self, wd: i32) {
        self.retiring.remove(&wd);
        if let Some(names) = self.names.remove(&wd) {
            self.used -= names.len();
            for (parent, name) in names {
                self.detach(parent, &name);
            }
        }
    }

    fn detach(&mut self, parent: i32, name: &OsStr) -> Option<(Arc<OsStr>, i32)> {
        let entries = self.children.get_mut(&parent)?;
        let result = entries.remove_entry(name);
        if entries.is_empty() {
            self.children.remove(&parent);
        }
        result
    }

    #[cfg(test)]
    pub(super) fn capped(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn usage(&self) -> (usize, usize) {
        (self.used, self.names.len())
    }
}

impl InotifyWatcher {
    pub(super) fn guard_file(&mut self, parent: i32, path: &Path) {
        if self.links.used >= self.links.limit {
            return;
        }
        let Some(name) = path.file_name() else { return };
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // ADD preserves an existing directory watch if the file type
        // changed in the interval since enumeration.
        let mask = libc::IN_ATTRIB | libc::IN_DONT_FOLLOW | libc::IN_MASK_ADD;
        let wd = unsafe { libc::inotify_add_watch(self.fd, cpath.as_ptr(), mask) };
        if wd < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSPC) {
                self.links.limit = self.links.used;
            }
            return;
        }
        if self.paths.contains_key(&wd) {
            return;
        }
        let previous = self
            .links
            .children
            .get(&parent)
            .and_then(|children| children.get(name));
        if previous == Some(&wd) {
            return;
        }
        if previous.is_some() {
            self.release_name(parent, name);
        }
        self.links.retiring.remove(&wd);
        let name = Arc::<OsStr>::from(name);
        self.links
            .children
            .entry(parent)
            .or_default()
            .insert(name.clone(), wd);
        self.links
            .names
            .entry(wd)
            .or_default()
            .insert((parent, name));
        self.links.used += 1;
    }

    fn retire_guard(&mut self, wd: i32) {
        // There can still be ATTRIB events before the queued IN_IGNORED.
        // They must not trigger a spurious full-root reconciliation.
        if self.links.retiring.len() < 8192 {
            self.links.retiring.insert(wd);
        }
        unsafe {
            libc::inotify_rm_watch(self.fd, wd);
        }
    }

    fn release_child_guard(&mut self, wd: i32, parent: i32, name: Arc<OsStr>) {
        if let Some(entries) = self.links.names.get_mut(&wd) {
            if entries.remove(&(parent, name)) {
                self.links.used -= 1;
            }
            if entries.is_empty() {
                self.links.names.remove(&wd);
                self.retire_guard(wd);
            }
        }
    }

    pub(super) fn release_name(&mut self, parent: i32, name: &OsStr) {
        if let Some((name, wd)) = self.links.detach(parent, name) {
            self.release_child_guard(wd, parent, name);
        }
    }

    pub(super) fn release_children(&mut self, parent: i32) {
        if let Some(children) = self.links.children.remove(&parent) {
            for (name, wd) in children {
                self.release_child_guard(wd, parent, name);
            }
        }
    }

    pub(super) fn release_guards(&mut self) {
        for wd in std::mem::take(&mut self.links.names).into_keys() {
            self.retire_guard(wd);
        }
        self.links.children = HashMap::new();
        self.links.used = 0;
        self.links.limit = 0;
    }

    pub(super) fn handle_guard(&mut self, wd: i32, mask: u32, tx: &EventSender) -> bool {
        if self.links.retiring.contains(&wd) {
            if mask & libc::IN_IGNORED != 0 {
                self.links.retiring.remove(&wd);
            }
            return true;
        }
        let Some(names) = self.links.names.get(&wd) else {
            return false;
        };
        if mask & libc::IN_IGNORED != 0 {
            self.links.forget(wd);
            return true;
        }
        // One update refreshes all aliases by identity. Once the first
        // outside link is known, probes cover writes through that name.
        if mask & libc::IN_ATTRIB != 0 {
            if let Some((dir, name)) = names.iter().next() {
                if let Some(parent) = self.paths.get(dir) {
                    let path = parent.join(name.as_ref());
                    let mut changed =
                        event(Action::Upsert, path, false, "inotify", Actor::unknown());
                    changed.event_kind = EVENT_ATTRIB;
                    let _ = tx.send(changed);
                }
            }
        }
        true
    }
}
