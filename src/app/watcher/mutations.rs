use super::*;

fn actor_id_cached(
    tx: &Transaction<'_>,
    actor: &Actor,
    at: i64,
    caches: &mut DbCaches,
) -> Result<i64, String> {
    let key = actor.executable.clone();
    let timestamp = at / 1_000_000_000;
    if let Some(cached) = caches.actors.get_mut(&key) {
        if cached.last_seen != timestamp {
            tx.prepare_cached("UPDATE actors SET classification=?2, last_seen=?3 WHERE id=?1")
                .map_err(|e| e.to_string())?
                .execute(params![cached.id, actor.classification, timestamp])
                .map_err(|e| e.to_string())?;
            cached.last_seen = timestamp;
        }
        return Ok(cached.id);
    }
    tx.prepare_cached(
        "INSERT INTO actors(executable, classification, first_seen, last_seen)
         VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(executable) DO UPDATE SET classification=excluded.classification,
             last_seen=excluded.last_seen",
    )
    .map_err(|e| e.to_string())?
    .execute(params![key, actor.classification, timestamp])
    .map_err(|e| e.to_string())?;
    let id = tx
        .prepare_cached("SELECT id FROM actors WHERE executable=?1")
        .map_err(|e| e.to_string())?
        .query_row([&actor.executable], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    caches.insert_actor(
        actor.executable.clone(),
        CachedActor {
            id,
            last_seen: timestamp,
        },
    );
    Ok(id)
}

fn ensure_dir_cached(
    tx: &Transaction<'_>,
    path: &str,
    caches: &mut DbCaches,
) -> Result<i64, String> {
    if let Some(id) = caches.dirs.get(path).copied() {
        return Ok(id);
    }
    tx.prepare_cached("INSERT OR IGNORE INTO dirs(path) VALUES (?1)")
        .map_err(|e| e.to_string())?
        .execute([path])
        .map_err(|e| e.to_string())?;
    let id = tx
        .prepare_cached("SELECT id FROM dirs WHERE path=?1")
        .map_err(|e| e.to_string())?
        .query_row([path], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    caches.dirs.insert(path.to_string(), id);
    Ok(id)
}

fn ensure_name_cached(
    tx: &Transaction<'_>,
    name: &str,
    caches: &mut DbCaches,
) -> Result<i64, String> {
    if let Some(id) = caches.names.get(name).copied() {
        return Ok(id);
    }
    tx.prepare_cached("INSERT OR IGNORE INTO strings(value) VALUES (?1)")
        .map_err(|e| e.to_string())?
        .execute([name])
        .map_err(|e| e.to_string())?;
    let id = tx
        .prepare_cached("SELECT id FROM strings WHERE value=?1")
        .map_err(|e| e.to_string())?
        .query_row([name], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    caches.names.insert(name.to_string(), id);
    Ok(id)
}

pub(super) fn upsert_path(
    tx: &Transaction<'_>,
    raw_path: &Path,
    is_dir_hint: bool,
    actor: &Actor,
    event_kind: i64,
    caches: &mut DbCaches,
) -> Result<IndexedPathState, String> {
    let metadata = match fs::symlink_metadata(raw_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            remove_path(tx, raw_path, is_dir_hint, caches)?;
            return Ok(IndexedPathState::Missing);
        }
        Err(error) => return Err(error.to_string()),
    };
    upsert_observed_path(tx, raw_path, actor, event_kind, caches, &metadata)
}

fn upsert_observed_path(
    tx: &Transaction<'_>,
    raw_path: &Path,
    actor: &Actor,
    event_kind: i64,
    caches: &mut DbCaches,
    metadata: &fs::Metadata,
) -> Result<IndexedPathState, String> {
    let path = normalize_index_dir(raw_path);
    let is_dir = metadata.is_dir();
    let kind = index_kind(fsx::EntryKind::from_file_type(metadata.file_type()));
    let (parent_key, name) = path
        .rsplit_once('/')
        .map(|(parent, name)| (if parent.is_empty() { "/" } else { parent }, name))
        .ok_or_else(|| "event path has no parent".to_string())?;
    let dir_id = ensure_dir_chain_encoded(tx, parent_key, caches)?;
    let name_id = ensure_name_cached(tx, name, caches)?;
    let actor_id = actor_id_cached(tx, actor, now_nanos(), caches)?;
    let facts = index_metadata(
        kind,
        &fsx::metadata_snapshot(metadata),
        metadata.created().ok(),
    );
    tx.prepare_cached("DELETE FROM entries WHERE dir_id=?1 AND name_id=?2 AND kind<>?3")
        .map_err(|e| e.to_string())?
        .execute(params![dir_id, name_id, kind])
        .map_err(|e| e.to_string())?;
    tx.prepare_cached(
        "INSERT INTO entries(dir_id, name_id, kind, mtime, size, allocated_size, activity,
                             device, inode, link_count, event_kind, actor_id, actor_uid,
                             actor_pid, event_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(dir_id, name_id, kind) DO UPDATE SET mtime=excluded.mtime,
             size=excluded.size, allocated_size=excluded.allocated_size,
             activity=excluded.activity, device=excluded.device, inode=excluded.inode,
             link_count=excluded.link_count, event_kind=excluded.event_kind,
             actor_id=CASE WHEN excluded.event_kind = 6
                                OR excluded.actor_id = (SELECT id FROM actors WHERE executable = 'unknown')
                           THEN entries.actor_id ELSE excluded.actor_id END,
             actor_uid=CASE WHEN excluded.event_kind = 6
                                 OR excluded.actor_id = (SELECT id FROM actors WHERE executable = 'unknown')
                            THEN entries.actor_uid ELSE excluded.actor_uid END,
             actor_pid=CASE WHEN excluded.event_kind = 6
                                 OR excluded.actor_id = (SELECT id FROM actors WHERE executable = 'unknown')
                            THEN entries.actor_pid ELSE excluded.actor_pid END,
             event_at=CASE WHEN excluded.event_kind = 6
                                OR excluded.actor_id = (SELECT id FROM actors WHERE executable = 'unknown')
                           THEN entries.event_at ELSE excluded.event_at END",
    )
    .map_err(|e| e.to_string())?
    .execute(params![
            dir_id,
            name_id,
            kind,
            facts.mtime(),
            facts.size(),
            facts.allocated_size(),
            facts.activity(),
            facts.device(),
            facts.inode(),
            facts.link_count(),
            event_kind,
            actor_id,
            actor.uid,
            actor.pid,
            now_nanos(),
        ])
    .map_err(|e| e.to_string())?;
    if kind != 1 && metadata.nlink() > 1 {
        maintenance::dirty(tx, facts)?;
    }
    if is_dir {
        ensure_dir_cached(tx, &path, caches)?;
    }
    Ok(if is_dir {
        IndexedPathState::Directory
    } else {
        IndexedPathState::NonDirectory
    })
}

fn upsert_parent_directory(
    tx: &Transaction<'_>,
    root: &RootState,
    path: &Path,
    actor: &Actor,
    event_kind: i64,
    caches: &mut DbCaches,
) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent == root.path || !parent.starts_with(&root.path) {
        return Ok(());
    }
    let parent_key = normalize_index_dir(parent);
    if is_root_index_excluded_path(&root.key, &parent_key) {
        return Ok(());
    }
    let _ = upsert_path(tx, parent, true, actor, event_kind, caches)?;
    Ok(())
}

pub(super) fn upsert_parent_directory_once(
    tx: &Transaction<'_>,
    root: &RootState,
    path: &Path,
    actor: &Actor,
    event_kind: i64,
    caches: &mut DbCaches,
    touched: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if !touched.insert(parent.to_path_buf()) {
        return Ok(());
    }
    upsert_parent_directory(tx, root, path, actor, event_kind, caches)
}

fn ensure_dir_chain_encoded(
    tx: &Transaction<'_>,
    key: &str,
    caches: &mut DbCaches,
) -> Result<i64, String> {
    if let Some(id) = caches.dirs.get(key).copied() {
        return Ok(id);
    }
    ensure_dir_cached(tx, "/", caches)?;
    if key == "/" {
        return ensure_dir_cached(tx, key, caches);
    }
    let mut current = String::from("/");
    for component in key.trim_start_matches('/').split('/') {
        if !current.ends_with('/') {
            current.push('/');
        }
        current.push_str(component);
        ensure_dir_cached(tx, &current, caches)?;
    }
    ensure_dir_cached(tx, key, caches)
}

pub(super) fn remove_path(
    tx: &Transaction<'_>,
    raw_path: &Path,
    is_dir_hint: bool,
    caches: &mut DbCaches,
) -> Result<(), String> {
    let path = normalize_index_dir(raw_path);
    if path == "/" {
        return Ok(());
    }
    let (parent_key, name) = path
        .rsplit_once('/')
        .map(|(parent, name)| (if parent.is_empty() { "/" } else { parent }, name))
        .ok_or_else(|| "removed path has no parent".to_string())?;
    let name_id = if let Some(id) = caches.names.get(name).copied() {
        Some(id)
    } else {
        let id: Option<i64> = tx
            .prepare_cached("SELECT id FROM strings WHERE value=?1")
            .map_err(|e| e.to_string())?
            .query_row([name], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(id) = id {
            caches.names.insert(name.to_string(), id);
        }
        id
    };
    let parent_id = if let Some(id) = caches.dirs.get(parent_key).copied() {
        Some(id)
    } else {
        let id: Option<i64> = tx
            .prepare_cached("SELECT id FROM dirs WHERE path=?1")
            .map_err(|e| e.to_string())?
            .query_row([parent_key], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(id) = id {
            caches.dirs.insert(parent_key.to_string(), id);
        }
        id
    };
    let subtree_prefix = index_path_prefix(&path);
    let subtree_end = format!("{}0", subtree_prefix.trim_end_matches('/'));
    let is_dir = is_dir_hint || caches.dirs.contains_key(&path) || {
        tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dirs WHERE path=?1)")
            .map_err(|e| e.to_string())?
            .query_row([&path], |row| row.get::<_, i64>(0))
            .map_err(|e| e.to_string())?
            > 0
    };
    if is_dir {
        tx.prepare_cached(
            "DELETE FROM entries WHERE dir_id IN
             (SELECT id FROM dirs WHERE path=?1 OR (path>=?2 AND path<?3))
             OR (dir_id=?4 AND name_id=?5)",
        )
        .map_err(|e| e.to_string())?
        .execute(params![
            path,
            subtree_prefix,
            subtree_end,
            parent_id,
            name_id
        ])
        .map_err(|e| e.to_string())?;
        tx.prepare_cached("DELETE FROM dirs WHERE path=?1 OR (path>=?2 AND path<?3)")
            .map_err(|e| e.to_string())?
            .execute(params![path, subtree_prefix, subtree_end])
            .map_err(|e| e.to_string())?;
        caches.invalidate_dirs_below(&path);
    } else if let (Some(parent_id), Some(name_id)) = (parent_id, name_id) {
        tx.prepare_cached("DELETE FROM entries WHERE dir_id=?1 AND name_id=?2")
            .map_err(|e| e.to_string())?
            .execute(params![parent_id, name_id])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn move_indexed_directory(
    tx: &Transaction<'_>,
    old_path: &Path,
    new_path: &Path,
    actor: &Actor,
    event_kind: i64,
    caches: &mut DbCaches,
) -> Result<bool, String> {
    let old = normalize_index_dir(old_path);
    let new = normalize_index_dir(new_path);
    if old == "/" || old == new {
        return Ok(false);
    }
    if !fs::symlink_metadata(new_path)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false)
    {
        return Ok(false);
    }
    let indexed: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM dirs WHERE path=?1)")
        .map_err(|e| e.to_string())?
        .query_row([&old], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if !indexed {
        return Ok(false);
    }

    // A filesystem rename preserves every descendant. Rewrite the pooled
    // directory prefix instead of deleting and restating the whole subtree.
    remove_path(tx, new_path, true, caches)?;
    remove_exact_entry(tx, &old, caches)?;
    let old_prefix = index_path_prefix(&old);
    let old_end = format!("{}0", old_prefix.trim_end_matches('/'));
    tx.prepare_cached(
        "UPDATE dirs
         SET path=CASE WHEN path=?1 THEN ?2
                       ELSE ?2 || substr(path, length(?1) + 1) END
         WHERE path=?1 OR (path>=?3 AND path<?4)",
    )
    .map_err(|e| e.to_string())?
    .execute(params![old, new, old_prefix, old_end])
    .map_err(|e| e.to_string())?;
    caches.invalidate_dirs_below(&old);
    caches.invalidate_dirs_below(&new);
    Ok(upsert_path(tx, new_path, true, actor, event_kind, caches)? == IndexedPathState::Directory)
}

fn remove_exact_entry(
    tx: &Transaction<'_>,
    path: &str,
    caches: &mut DbCaches,
) -> Result<(), String> {
    let path = Path::new(path);
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let Some(name) = path.file_name() else {
        return Ok(());
    };
    let parent = normalize_index_dir(parent);
    let name = name.to_string_lossy();
    tx.prepare_cached(
        "DELETE FROM entries
         WHERE dir_id=(SELECT id FROM dirs WHERE path=?1)
           AND name_id=(SELECT id FROM strings WHERE value=?2)",
    )
    .map_err(|e| e.to_string())?
    .execute(params![parent, name.as_ref()])
    .map_err(|e| e.to_string())?;
    caches.invalidate_dirs_below(path.to_string_lossy().as_ref());
    Ok(())
}

pub(super) fn reconcile_subtree(
    conn: &mut Connection,
    path: &Path,
    opts: &Options,
    caches: &mut DbCaches,
) -> Result<(), String> {
    let path = path.to_path_buf();
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    if !metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_dir())
    {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        caches.validate(&tx)?;
        if metadata.is_some() {
            // This first probe preceded transaction acquisition: refresh it at
            // publication rather than reusing a possibly stale observation.
            let _ = upsert_path(
                &tx,
                &path,
                false,
                &Actor::reconcile(),
                EVENT_RECONCILE,
                caches,
            )?;
        } else {
            remove_path(&tx, &path, true, caches)?;
        }
        maintenance::finish(&tx, caches, true)?;
        return tx.commit().map_err(|e| e.to_string());
    }
    let root_key = normalize_index_dir(&path);
    let threads = scan_threads_for_root(opts, &path, opts.threads_override);
    let entries = scan_index_root_cancellable(&path, &root_key, threads, Some(&WATCH_STOP))?;
    reconcile_subtree_from_entries(conn, &path, entries, caches)
}

pub(super) fn reconcile_subtree_from_entries(
    conn: &mut Connection,
    path: &Path,
    entries: Vec<ScannedIndexEntry>,
    caches: &mut DbCaches,
) -> Result<(), String> {
    let root_key = normalize_index_dir(path);
    let prefix = index_path_prefix(&root_key);
    let end = format!("{}0", prefix.trim_end_matches('/'));
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    caches.validate(&tx)?;
    tx.prepare_cached(
        "DELETE FROM entries WHERE dir_id IN
         (SELECT id FROM dirs WHERE path=?1 OR (path>=?2 AND path<?3))",
    )
    .map_err(|e| e.to_string())?
    .execute(params![root_key, prefix, end])
    .map_err(|e| e.to_string())?;
    tx.prepare_cached("DELETE FROM dirs WHERE path>=?1 AND path<?2 AND path<>?3")
        .map_err(|e| e.to_string())?
        .execute(params![prefix, end, root_key])
        .map_err(|e| e.to_string())?;
    caches.invalidate_dirs_below(&root_key);
    ensure_dir_cached(&tx, &root_key, caches)?;
    let actor = Actor::reconcile();
    for entry in entries {
        let path = fsx::decode_lossless_path(&entry.path);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                upsert_observed_path(&tx, &path, &actor, EVENT_RECONCILE, caches, &metadata)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    maintenance::finish(&tx, caches, true)?;
    tx.commit().map_err(|e| e.to_string())
}
