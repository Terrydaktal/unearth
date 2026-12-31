use super::*;

pub(crate) fn purge_index_root(root_raw: &str) -> Result<(), String> {
    purge_index_root_path(Path::new(&expand_home_path(root_raw)))
}

pub(crate) fn purge_index_root_path(root_raw: &Path) -> Result<(), String> {
    let root_key = normalize_index_root_path(root_raw)?;
    let root_prefix = index_path_prefix(&root_key);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let mut conn = initialize_index_db()?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let active_watch_roots = tx
        .prepare("SELECT root FROM watch_state WHERE online = 1 AND status != 'stopped'")
        .map_err(|e| e.to_string())?
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    if active_watch_roots.iter().any(|watch_root| {
        watch_root == &root_key
            || watch_root.starts_with(&root_prefix)
            || root_key.starts_with(&index_path_prefix(watch_root))
    }) {
        return Err(format!(
            "cannot purge {} while an overlapping live watcher is active; stop the watcher first",
            root_key
        ));
    }
    let mut impacted_roots = Vec::<String>::new();
    {
        let mut stmt = tx
            .prepare("SELECT root FROM indexed_roots")
            .map_err(|e| e.to_string())?;
        let roots = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for root in roots {
            let root = root.map_err(|e| e.to_string())?;
            let indexed_prefix = index_path_prefix(&root);
            if root == root_key
                || root.starts_with(&root_prefix)
                || root_key.starts_with(&indexed_prefix)
            {
                impacted_roots.push(root);
            }
        }
    }
    tx.execute(
        "DELETE FROM entries WHERE dir_id IN (
            SELECT id FROM dirs WHERE path = ?1 OR (path >= ?2 AND path < ?3)
        )",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM dirs WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM indexed_roots WHERE root = ?1 OR (root >= ?2 AND root < ?3)",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM watch_state WHERE root = ?1 OR (root >= ?2 AND root < ?3)",
        params![root_key, root_prefix, root_prefix_end],
    )
    .map_err(|e| e.to_string())?;
    for impacted_root in &impacted_roots {
        tx.execute("DELETE FROM indexed_roots WHERE root = ?1", [impacted_root])
            .map_err(|e| e.to_string())?;
    }
    tx.execute(
        "DELETE FROM strings WHERE id NOT IN (
            SELECT DISTINCT name_id FROM entries
        )",
        [],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    let mut state_roots = impacted_roots;
    state_roots.push(root_key);
    state_roots.sort();
    state_roots.dedup();
    for state_root in state_roots {
        if let Some(stamp_path) = index_state_path(&state_root, "stamp") {
            let _ = fs::remove_file(stamp_path);
        }
        // Leave refresh locks alone. A concurrent refresh owns its lock and
        // will remove it; deleting it here could allow two writers to race.
        if let Some(snapshot_path) = index_snapshot_path(&state_root) {
            let _ = fs::remove_file(snapshot_path);
        }
        if let Some(manifest_path) = index_manifest_path(&state_root) {
            let _ = fs::remove_file(manifest_path);
        }
        if let Some(delta_path) = index_delta_path(&state_root) {
            let _ = fs::remove_file(delta_path);
        }
        if let Some(legacy_path) = index_state_path(&state_root, "snapshot") {
            let _ = fs::remove_file(legacy_path);
        }
    }
    Ok(())
}
