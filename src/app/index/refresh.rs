mod discovery;
pub(crate) use discovery::*;
mod entries;
pub(crate) use entries::*;
mod sidecars;
pub(crate) use sidecars::*;
mod paths;
pub(crate) use paths::*;
mod prefilter;
pub(crate) use prefilter::*;
mod purge;
pub(crate) use purge::*;

use super::*;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::atomic::{AtomicBool, Ordering};

/// Nullable metadata without reserving any valid integer as a sentinel.
/// All absent slots are zeroed so equality remains semantic equality.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct IndexMetadata {
    pub(crate) values: [i64; 7],
    pub(crate) present: u8,
}

impl IndexMetadata {
    pub(crate) fn new(values: [Option<i64>; 7]) -> Self {
        let mut metadata = Self::default();
        for (index, value) in values.into_iter().enumerate() {
            if let Some(value) = value {
                metadata.values[index] = value;
                metadata.present |= 1 << index;
            }
        }
        metadata
    }

    pub(crate) fn get(self, index: usize) -> Option<i64> {
        (self.present & (1 << index) != 0).then_some(self.values[index])
    }

    pub(crate) fn mtime(self) -> Option<i64> {
        self.get(0)
    }
    pub(crate) fn size(self) -> Option<i64> {
        self.get(1)
    }
    pub(crate) fn allocated_size(self) -> Option<i64> {
        self.get(2)
    }
    pub(crate) fn activity(self) -> Option<i64> {
        self.get(3)
    }
    pub(crate) fn device(self) -> Option<i64> {
        self.get(4)
    }
    pub(crate) fn inode(self) -> Option<i64> {
        self.get(5)
    }
    pub(crate) fn link_count(self) -> Option<i64> {
        self.get(6)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PendingIndexEntry {
    pub(crate) dir_id: i64,
    pub(crate) name_id: i64,
    pub(crate) kind: i64,
    pub(crate) metadata: IndexMetadata,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ScannedIndexEntry {
    pub(crate) path: String,
    pub(crate) kind: i64,
    pub(crate) metadata: IndexMetadata,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ExistingIndexEntry<'a> {
    pub(crate) dir_id: i64,
    pub(crate) name_id: i64,
    pub(crate) path: Cow<'a, str>,
    pub(crate) kind: i64,
    pub(crate) metadata: IndexMetadata,
}

#[derive(Clone, Debug)]
pub(crate) struct IndexDeltaEntry {
    added: bool,
    dir_id: i64,
    name_id: i64,
    pub(crate) kind: i64,
    pub(crate) path: String,
}

pub(crate) fn refresh_index_root(root_raw: &str, opts: &Options) -> Result<(), String> {
    refresh_index_root_cancellable(root_raw, opts, None)
}

pub(crate) fn refresh_index_root_path(root_raw: &Path, opts: &Options) -> Result<(), String> {
    refresh_index_root_path_cancellable(root_raw, opts, None)
}

pub(crate) fn refresh_index_root_cancellable(
    root_raw: &str,
    opts: &Options,
    cancel: Option<&'static AtomicBool>,
) -> Result<(), String> {
    refresh_index_root_path_cancellable(Path::new(&expand_home_path(root_raw)), opts, cancel)
}

fn refresh_index_root_path_cancellable(
    root_raw: &Path,
    opts: &Options,
    cancel: Option<&'static AtomicBool>,
) -> Result<(), String> {
    let root = fs::canonicalize(expand_home_path_os(root_raw)).map_err(|e| e.to_string())?;
    if !root.is_dir() {
        return Err(format!(
            "--index-refresh target '{}' is not a directory",
            root_raw.display()
        ));
    }
    let root_key = normalize_index_dir(&root);
    let lock_path = index_state_path(&root_key, "lock")
        .ok_or_else(|| "unable to resolve index refresh lock path".to_string())?;
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let _lease = acquire_refresh_lock(&lock_path)
        .map_err(|e| format!("cannot lock index refresh for {root_key}: {e}"))?;
    let scan_threads = scan_threads_for_root(opts, &root, opts.threads_override);
    let scanned_entries = scan_index_root_cancellable(&root, &root_key, scan_threads, cancel)?;
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("index scan interrupted".to_string());
    }
    refresh_index_root_from_scan(&root_key, scanned_entries)
}

pub(crate) fn refresh_index_root_from_scan(
    root_key: &str,
    mut scanned_entries: Vec<ScannedIndexEntry>,
) -> Result<(), String> {
    let root_prefix = index_path_prefix(root_key);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    sort_and_dedup_scanned_index_entries(&mut scanned_entries);
    let fingerprint = index_fingerprint(&scanned_entries);
    let fingerprint_key = index_fingerprint_key(root_key);
    let mut conn = initialize_index_db()?;
    let superseded_roots = {
        let mut stmt = conn
            .prepare(
                "SELECT root FROM indexed_roots
                 WHERE root >= ?1 AND root < ?2 AND root != ?3",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![root_prefix, root_prefix_end, root_key], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let previous_fingerprint = index_fingerprint_value(&tx, &fingerprint_key)?;
    let manifest = previous_fingerprint
        .as_ref()
        .and_then(|_| open_index_manifest(root_key).ok().flatten());
    let mut existing_entries = if let (Some(manifest), Some(previous_fingerprint)) =
        (manifest.as_ref(), previous_fingerprint.as_deref())
    {
        match parse_index_manifest(manifest, root_key, previous_fingerprint) {
            Ok(entries) => entries,
            Err(_) => load_existing_index_entries(&tx, root_key, &root_prefix, &root_prefix_end)?,
        }
    } else {
        load_existing_index_entries(&tx, root_key, &root_prefix, &root_prefix_end)?
    };
    super::workers::sort_unstable_by(&mut existing_entries, |a, b| {
        compare_index_entry(&a.path, a.kind, &b.path, b.kind)
    });
    let (removed_entry_indices, added_entry_indices, updated_entry_indices) =
        diff_index_entries(&scanned_entries, &existing_entries);
    let changed_count = removed_entry_indices.len() + added_entry_indices.len();
    let incremental_limit = incremental_change_limit(existing_entries.len(), scanned_entries.len());
    if !existing_entries.is_empty() && changed_count <= incremental_limit {
        delete_index_entries(&tx, &existing_entries, &removed_entry_indices)?;
        update_index_entries_metadata(
            &tx,
            &existing_entries,
            &scanned_entries,
            &updated_entry_indices,
        )?;
        apply_index_metadata_updates(
            &mut existing_entries,
            &scanned_entries,
            &updated_entry_indices,
        );

        let mut select_string = tx
            .prepare("SELECT id FROM strings WHERE value = ?1")
            .map_err(|e| e.to_string())?;
        let mut insert_string = tx
            .prepare("INSERT INTO strings(value) VALUES (?1) RETURNING id")
            .map_err(|e| e.to_string())?;
        let mut select_dir = tx
            .prepare("SELECT id FROM dirs WHERE path = ?1")
            .map_err(|e| e.to_string())?;
        let mut insert_dir = tx
            .prepare("INSERT INTO dirs(path) VALUES (?1) RETURNING id")
            .map_err(|e| e.to_string())?;
        let mut string_ids = HashMap::new();
        let mut dir_ids = HashMap::new();
        let mut pending_entries = Vec::with_capacity(added_entry_indices.len());
        let mut added_entries = HashMap::with_capacity(added_entry_indices.len());

        for &index in &added_entry_indices {
            let scanned = &scanned_entries[index];
            let Some((parent_key, name)) = split_index_entry_path(&scanned.path) else {
                continue;
            };
            let parent_id =
                get_or_insert_index_id(&mut select_dir, &mut insert_dir, &mut dir_ids, parent_key)?;
            let name_id = get_or_insert_index_id(
                &mut select_string,
                &mut insert_string,
                &mut string_ids,
                name,
            )?;
            let pending = PendingIndexEntry {
                dir_id: parent_id,
                name_id,
                kind: scanned.kind,
                metadata: scanned.metadata,
            };
            pending_entries.push(pending);
            added_entries.insert(index, pending);
            if scanned.kind == 1 {
                get_or_insert_index_id(
                    &mut select_dir,
                    &mut insert_dir,
                    &mut dir_ids,
                    &scanned.path,
                )?;
            }
        }
        drop(select_string);
        drop(insert_string);
        drop(select_dir);
        drop(insert_dir);
        insert_index_entries(&tx, &pending_entries)?;
        tx.execute(
            "DELETE FROM dirs
             WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
               AND NOT EXISTS (SELECT 1 FROM entries WHERE entries.dir_id = dirs.id)",
            params![root_key, root_prefix, root_prefix_end],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM indexed_roots WHERE root = ?1 OR (root >= ?2 AND root < ?3)",
            params![root_key, root_prefix, root_prefix_end],
        )
        .map_err(|e| e.to_string())?;
        let refreshed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        tx.execute(
            "INSERT INTO indexed_roots(root, refreshed_at) VALUES (?1, ?2)",
            params![root_key, refreshed_at],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES (?1, ?2)",
            params![fingerprint_key, fingerprint],
        )
        .map_err(|e| e.to_string())?;
        if removed_entry_indices.is_empty() && added_entry_indices.is_empty() {
            tx.commit().map_err(|e| e.to_string())?;
            remove_index_sidecars_for_roots(&superseded_roots);
            if previous_fingerprint.is_none() {
                rebuild_index_base_sidecars(&conn, root_key, &fingerprint)?;
            } else if !updated_entry_indices.is_empty() {
                write_manifest_from_existing(root_key, &fingerprint, &existing_entries)?;
            } else if !index_sidecars_are_current(root_key, &fingerprint) {
                rebuild_index_base_sidecars(&conn, root_key, &fingerprint)?;
            }
            if let Some(stamp) = index_state_path(root_key, "stamp") {
                write_stamp(&stamp);
            }
            return Ok(());
        }
        let mut delta = if let Some(previous) = previous_fingerprint.as_deref() {
            read_index_delta(root_key, previous)?
        } else {
            BTreeMap::new()
        };
        for index in &removed_entry_indices {
            let entry = &existing_entries[*index];
            let key = (entry.path.to_string(), entry.kind);
            if delta.get(&key).is_some_and(|record| record.added) {
                delta.remove(&key);
            } else {
                delta.insert(
                    key,
                    IndexDeltaEntry {
                        added: false,
                        dir_id: entry.dir_id,
                        name_id: entry.name_id,
                        kind: entry.kind,
                        path: entry.path.to_string(),
                    },
                );
            }
        }
        for (&index, entry) in &added_entries {
            let scanned = &scanned_entries[index];
            let key = (scanned.path.clone(), scanned.kind);
            if delta.get(&key).is_some_and(|record| !record.added) {
                delta.remove(&key);
            } else {
                delta.insert(
                    key,
                    IndexDeltaEntry {
                        added: true,
                        dir_id: entry.dir_id,
                        name_id: entry.name_id,
                        kind: entry.kind,
                        path: scanned.path.clone(),
                    },
                );
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        remove_index_sidecars_for_roots(&superseded_roots);
        write_incremental_manifest(
            root_key,
            &fingerprint,
            &scanned_entries,
            &existing_entries,
            &added_entries,
        )?;
        let snapshot_exists = index_snapshot_path(root_key).is_some_and(|path| path.is_file());
        if previous_fingerprint.is_none()
            || !snapshot_exists
            || delta.len() >= INDEX_DELTA_COMPACT_RECORDS
        {
            rebuild_index_base_sidecars(&conn, root_key, &fingerprint)?;
        } else {
            write_index_delta(root_key, &fingerprint, &scanned_entries, &delta)?;
        }
        if let Some(stamp) = index_state_path(root_key, "stamp") {
            write_stamp(&stamp);
        }
        return Ok(());
    }
    if existing_entries.is_empty() && scanned_entries.len() <= 10_000 {
        let mut select_dir = tx
            .prepare("SELECT id FROM dirs WHERE path = ?1")
            .map_err(|e| e.to_string())?;
        let mut insert_dir = tx
            .prepare("INSERT INTO dirs(path) VALUES (?1) RETURNING id")
            .map_err(|e| e.to_string())?;
        let mut select_string = tx
            .prepare("SELECT id FROM strings WHERE value = ?1")
            .map_err(|e| e.to_string())?;
        let mut insert_string = tx
            .prepare("INSERT INTO strings(value) VALUES (?1) RETURNING id")
            .map_err(|e| e.to_string())?;
        let mut dir_ids = HashMap::new();
        let mut string_ids = HashMap::new();
        get_or_insert_index_id(&mut select_dir, &mut insert_dir, &mut dir_ids, root_key)?;
        let mut pending_entries = Vec::with_capacity(scanned_entries.len());
        for scanned in &scanned_entries {
            let Some((parent_key, name)) = split_index_entry_path(&scanned.path) else {
                continue;
            };
            let parent_id =
                get_or_insert_index_id(&mut select_dir, &mut insert_dir, &mut dir_ids, parent_key)?;
            let name_id = get_or_insert_index_id(
                &mut select_string,
                &mut insert_string,
                &mut string_ids,
                name,
            )?;
            if scanned.kind == 1 {
                get_or_insert_index_id(
                    &mut select_dir,
                    &mut insert_dir,
                    &mut dir_ids,
                    &scanned.path,
                )?;
            }
            pending_entries.push(PendingIndexEntry {
                dir_id: parent_id,
                name_id,
                kind: scanned.kind,
                metadata: scanned.metadata,
            });
        }
        drop(select_dir);
        drop(insert_dir);
        drop(select_string);
        drop(insert_string);
        insert_index_entries(&tx, &pending_entries)?;
        let refreshed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        tx.execute(
            "INSERT OR REPLACE INTO indexed_roots(root, refreshed_at) VALUES (?1, ?2)",
            params![root_key, refreshed_at],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES (?1, ?2)",
            params![fingerprint_key, fingerprint],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        remove_index_sidecars_for_roots(&superseded_roots);
        rebuild_index_base_sidecars(&conn, root_key, &fingerprint)?;
        if let Some(stamp) = index_state_path(root_key, "stamp") {
            write_stamp(&stamp);
        }
        return Ok(());
    }
    drop(existing_entries);

    tx.execute(
        "DELETE FROM entries WHERE dir_id IN (
            SELECT id FROM dirs WHERE path = ?1 OR (path >= ?2 AND path < ?3)
        )",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM indexed_roots WHERE root = ?1 OR (root >= ?2 AND root < ?3)",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;

    let string_values = scanned_entries
        .iter()
        .filter_map(|scanned| {
            split_index_entry_path(&scanned.path).map(|(_, name)| name.to_owned())
        })
        .collect::<std::collections::HashSet<_>>();
    let mut string_ids = load_existing_string_ids(&tx, &string_values)?;
    let mut dir_ids = load_index_id_map(
        &tx,
        "SELECT id, path FROM dirs
         WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![root_key, root_prefix, root_prefix_end],
    )?;
    let mut next_string_id = next_index_id(&tx, "strings")?;
    let mut next_dir_id = next_index_id(&tx, "dirs")?;
    let mut insert_string = tx
        .prepare("INSERT INTO strings(id, value) VALUES (?1, ?2)")
        .map_err(|e| e.to_string())?;
    let mut insert_dir = tx
        .prepare("INSERT INTO dirs(id, path) VALUES (?1, ?2)")
        .map_err(|e| e.to_string())?;
    ensure_index_id(&mut insert_dir, &mut dir_ids, &mut next_dir_id, root_key)?;
    let mut pending_entries = Vec::<PendingIndexEntry>::new();

    for scanned in &scanned_entries {
        let path_key = &scanned.path;
        let Some((parent_key, name)) = split_index_entry_path(path_key) else {
            continue;
        };
        let parent_id =
            ensure_index_id(&mut insert_dir, &mut dir_ids, &mut next_dir_id, parent_key)?;
        let name_id = ensure_index_id(
            &mut insert_string,
            &mut string_ids,
            &mut next_string_id,
            name,
        )?;
        let kind = scanned.kind;
        pending_entries.push(PendingIndexEntry {
            dir_id: parent_id,
            name_id,
            kind,
            metadata: scanned.metadata,
        });
        if kind == 1 {
            ensure_index_id(&mut insert_dir, &mut dir_ids, &mut next_dir_id, path_key)?;
        }
    }
    drop(insert_dir);
    drop(insert_string);
    insert_index_entries(&tx, &pending_entries)?;
    drop(dir_ids);
    drop(string_ids);
    tx.execute(
        "DELETE FROM dirs
         WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
           AND NOT EXISTS (SELECT 1 FROM entries WHERE entries.dir_id = dirs.id)",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;
    let refreshed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    tx.execute(
        "INSERT OR REPLACE INTO indexed_roots(root, refreshed_at) VALUES (?1, ?2)",
        params![root_key, refreshed_at],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT OR REPLACE INTO index_meta(key, value) VALUES (?1, ?2)",
        params![fingerprint_key, fingerprint],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    remove_index_sidecars_for_roots(&superseded_roots);
    remove_index_delta(root_key);
    if let Err(error) = write_index_snapshot_from_db(&conn, root_key) {
        if let Some(snapshot_path) = index_snapshot_path(root_key) {
            let _ = fs::remove_file(snapshot_path);
        }
        return Err(format!("failed to build index snapshot: {}", error));
    }
    write_manifest_from_scanned(root_key, &fingerprint, &scanned_entries, &pending_entries)?;
    if let Some(stamp) = index_state_path(root_key, "stamp") {
        write_stamp(&stamp);
    }
    Ok(())
}

pub(crate) fn index_root_is_known(conn: &Connection, root_key: &str) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
             FROM indexed_roots
             WHERE root = ?1
             LIMIT 1",
            params![root_key],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

pub(crate) fn covering_index_root(
    conn: &Connection,
    root_key: &str,
) -> Result<Option<String>, String> {
    let mut stmt = conn
        .prepare("SELECT root FROM indexed_roots")
        .map_err(|e| e.to_string())?;
    let roots = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut best = None;
    for root in roots {
        let root = root.map_err(|e| e.to_string())?;
        if (root == root_key
            || root == "/"
            || root_key.starts_with(&format!("{}/", root.trim_end_matches('/'))))
            && best
                .as_ref()
                .is_none_or(|current: &String| root.len() > current.len())
        {
            best = Some(root);
        }
    }
    Ok(best)
}

pub(crate) fn spawn_index_refresh(root_key: &str, opts: &Options, force: bool) {
    let Some(stamp_path) = index_state_path(root_key, "stamp") else {
        return;
    };
    if !force && stamp_path.is_file() && !path_age_at_least(&stamp_path, INDEX_REFRESH_MIN_AGE) {
        return;
    }
    let Some(lock_path) = index_state_path(root_key, "lock") else {
        return;
    };
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let Ok(exe) = env::current_exe() else { return };
    let mut command = Command::new(exe);
    command.arg("--index-refresh").arg(root_key);
    if opts.threads_explicit {
        command
            .arg("--threads")
            .arg(opts.threads_override.to_string());
    }
    let _ = query_lock::spawn(&mut command, &lock_path);
}

#[cfg(test)]
mod scan_completion_tests {
    use super::{normalize_index_dir, reject_child_read_error, scan_index_root_cancellable};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn string_lookup_exceeds_sqlite_variable_limit() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE strings (id INTEGER PRIMARY KEY, value TEXT UNIQUE);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<33001)
             INSERT INTO strings SELECT i, 'file-' || i FROM n;",
        )
        .unwrap();
        let names = (0..=33_001).map(|i| format!("file-{i}")).collect();
        let ids = super::load_existing_string_ids(&conn, &names).unwrap();
        assert_eq!(ids.len(), 33_001);
        assert!(!ids.contains_key("file-0"));
        assert!(ids.iter().all(|(name, id)| name == &format!("file-{id}")));
    }

    #[test]
    fn child_read_errors_abort_index_scans() {
        let source_error = "permission denied";
        let error = reject_child_read_error(
            Path::new("/unreadable"),
            Some(&source_error as &dyn std::fmt::Display),
        )
        .unwrap_err();

        assert!(error.contains("/unreadable"));
        assert!(error.contains("permission denied"));
        assert!(reject_child_read_error(Path::new("/readable"), None).is_ok());
    }

    #[test]
    fn index_scan_rejects_an_unreadable_subtree_when_permissions_are_enforced() {
        let root = std::env::temp_dir().join(format!(
            "unearth-index-unreadable-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let blocked = root.join("blocked");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(root.join("visible"), b"visible").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

        let permissions_enforced = fs::read_dir(&blocked).is_err();
        let result = scan_index_root_cancellable(&root, &normalize_index_dir(&root), 1, None);

        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&root).unwrap();

        if permissions_enforced {
            let error = result.expect_err("unreadable subtree must make the scan incomplete");
            assert!(error.contains("blocked"), "{error}");
        }
    }
}
