use super::*;

pub(super) fn reject_child_read_error(
    path: &Path,
    error: Option<&dyn std::fmt::Display>,
) -> Result<(), String> {
    match error {
        Some(error) => Err(format!(
            "index scan could not read directory '{}': {error}",
            path.display()
        )),
        None => Ok(()),
    }
}

pub(crate) fn scan_index_root_cancellable(
    root: &Path,
    root_key: &str,
    threads: usize,
    cancel: Option<&'static AtomicBool>,
) -> Result<Vec<ScannedIndexEntry>, String> {
    let entries = std::sync::Mutex::new(Vec::new());
    let error = std::sync::OnceLock::new();
    let end = deadline::current();
    let cancelled = || {
        cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
            || end.is_some_and(|deadline| std::time::Instant::now() >= deadline)
    };
    let pool = crate::app::index::workers::pool(threads);
    fsx::discovery::with_pool(root.to_owned(), pool.as_deref(), |dir, pending| {
        use fsx::scan::walk::{read_for_metadata, Action};
        if cancelled() || error.get().is_some() {
            return;
        }
        let mut batch = Vec::new();
        let result = read_for_metadata(dir, |entry| {
            if cancelled() || error.get().is_some() {
                return Ok(Action::Prune);
            }
            let child = entry.path();
            let path = normalize_index_dir(&child);
            if is_root_index_excluded_path(root_key, &path) {
                return Ok(Action::Skip);
            }
            let (meta, created) = entry
                .metadata()
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", child.display())))?;
            let kind = index_kind(meta.kind);
            if meta.kind.is_dir() {
                pending.push(child);
            }
            batch.push(ScannedIndexEntry {
                path,
                kind,
                metadata: index_metadata(kind, &meta, created),
            });
            Ok(Action::Visit)
        });
        if let Err(e) = result {
            let _ = error.set(reject_child_read_error(dir, Some(&e)).unwrap_err());
        } else {
            entries.lock().unwrap().append(&mut batch);
        }
    });
    if cancelled() {
        return Err("index scan interrupted".to_string());
    }
    if let Some(error) = error.into_inner() {
        return Err(error);
    }
    let entries = entries.into_inner().unwrap();
    Ok(entries)
}

/// Database kind codes shared by a full refresh, inotify and event replay.
pub(crate) fn index_kind(kind: fsx::EntryKind) -> i64 {
    match kind {
        fsx::EntryKind::Directory => 1,
        fsx::EntryKind::Symlink => 2,
        _ => 0,
    }
}

pub(crate) fn index_metadata(
    kind: i64,
    meta: &fsx::MetadataSnapshot,
    created: Option<SystemTime>,
) -> IndexMetadata {
    let modified = meta.modified.and_then(system_time_to_unix_nanos);
    let activity = modified.max(created.and_then(system_time_to_unix_nanos));
    // Even a singly linked file needs an identity: link(2) reports a
    // creation at the *new* name, not a change at the original path.
    let hardlink = kind != 1;
    let checked = |n| i64::try_from(n).ok();
    IndexMetadata::new([
        modified,
        checked(meta.logical_size),
        checked(meta.allocated_size),
        activity,
        meta.device.filter(|_| hardlink).and_then(checked),
        meta.inode.filter(|_| hardlink).and_then(checked),
        meta.links.and_then(checked),
    ])
}

#[cfg(feature = "watcher")]
pub(crate) fn populate_scanned_index_metadata_cancellable(
    entries: &mut [ScannedIndexEntry],
    threads: usize,
    cancel: Option<&'static AtomicBool>,
) -> Result<(), String> {
    let populate = |entry: &mut ScannedIndexEntry| {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return;
        }
        let path = if entry.path.contains('%') {
            Cow::Owned(fsx::decode_lossless_path(&entry.path))
        } else {
            Cow::Borrowed(Path::new(&entry.path))
        };
        entry.metadata = match fs::symlink_metadata(path) {
            Ok(meta) => index_metadata(
                entry.kind,
                &fsx::metadata_snapshot(&meta),
                meta.created().ok(),
            ),
            Err(_) => IndexMetadata::new([None; 7]),
        };
    };
    if threads == 1 {
        entries.iter_mut().for_each(populate);
    } else if let Some(pool) = crate::app::index::workers::pool(threads) {
        pool.install(|| entries.par_iter_mut().for_each(populate));
    } else {
        entries.iter_mut().for_each(populate);
    }
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        Err("index scan interrupted".to_string())
    } else {
        Ok(())
    }
}
