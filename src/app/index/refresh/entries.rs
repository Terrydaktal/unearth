use super::*;

pub(crate) fn mix_index_fingerprint(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58476d1ce4e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d049bb133111eb);
    value ^ (value >> 31)
}

pub(crate) fn index_fingerprint(entries: &[ScannedIndexEntry]) -> String {
    let mut xor = 0u64;
    let mut sum = 0u64;
    let mut rotated_sum = 0u64;
    for entry in entries {
        let mut hash = 0xcbf29ce484222325u64;
        for byte in entry.path.as_bytes() {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        hash = (hash ^ entry.kind as u64).wrapping_mul(0x100000001b3);
        let mixed = mix_index_fingerprint(hash);
        xor ^= mixed;
        sum = sum.wrapping_add(mixed);
        rotated_sum = rotated_sum.wrapping_add(mixed.rotate_left((mixed & 63) as u32));
    }
    format!("{}:{xor:016x}:{sum:016x}:{rotated_sum:016x}", entries.len())
}

pub(crate) fn index_fingerprint_key(root_key: &str) -> String {
    // v1 markers survive watch mutations, so never trust those manifests.
    format!("root_fingerprint_v2:{:016x}", stable_root_hash(root_key))
}

pub(crate) fn index_fingerprint_value(
    conn: &Connection,
    key: &str,
) -> Result<Option<String>, String> {
    match conn.query_row(
        "SELECT value FROM index_meta WHERE key = ?1",
        [key],
        |row| row.get(0),
    ) {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn load_index_id_map(
    conn: &Connection,
    sql: &str,
    query_params: impl rusqlite::Params,
) -> Result<HashMap<String, i64>, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(query_params, |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(0)?))
        })
        .map_err(|e| e.to_string())?;
    let mut ids = HashMap::new();
    for row in rows {
        let (value, id) = row.map_err(|e| e.to_string())?;
        ids.insert(value, id);
    }
    Ok(ids)
}

pub(super) fn load_existing_string_ids(
    conn: &Connection,
    values: &std::collections::HashSet<String>,
) -> Result<HashMap<String, i64>, String> {
    // A single root can have more distinct names than SQLite permits bindings.
    let mut ids = HashMap::new();
    let mut remaining = values.iter();
    let mut batch = Vec::with_capacity(INDEX_INSERT_BATCH_SIZE);
    while remaining.len() > 0 {
        batch.clear();
        batch.extend(remaining.by_ref().take(INDEX_INSERT_BATCH_SIZE));
        let placeholders = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT id, value FROM strings WHERE value IN ({placeholders})");
        let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params_from_iter(&batch), |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(0)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (value, id) = row.map_err(|e| e.to_string())?;
            ids.insert(value, id);
        }
    }
    Ok(ids)
}

pub(crate) fn next_index_id(conn: &Connection, table: &str) -> Result<i64, String> {
    conn.query_row(
        &format!("SELECT COALESCE(MAX(id), 0) + 1 FROM {table}"),
        [],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn ensure_index_id(
    stmt: &mut rusqlite::Statement<'_>,
    ids: &mut HashMap<String, i64>,
    next_id: &mut i64,
    value: &str,
) -> Result<i64, String> {
    if let Some(id) = ids.get(value) {
        return Ok(*id);
    }
    let id = *next_id;
    *next_id = next_id
        .checked_add(1)
        .ok_or_else(|| "index ID space exhausted".to_string())?;
    stmt.execute(params![id, value])
        .map_err(|e| e.to_string())?;
    ids.insert(value.to_string(), id);
    Ok(id)
}

pub(crate) fn insert_index_entries(
    tx: &rusqlite::Transaction<'_>,
    entries: &[PendingIndexEntry],
) -> Result<(), String> {
    for batch in entries.chunks(INDEX_INSERT_BATCH_SIZE) {
        let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "INSERT INTO entries(dir_id, name_id, kind, mtime, size, allocated_size, activity,
                                 device, inode, link_count) VALUES {values}
             ON CONFLICT(dir_id, name_id, kind) DO UPDATE SET
                 mtime=excluded.mtime,
                 size=excluded.size,
                 allocated_size=excluded.allocated_size,
                 activity=excluded.activity,
                 device=excluded.device,
                 inode=excluded.inode,
                 link_count=excluded.link_count"
        );
        let mut params = Vec::<rusqlite::types::Value>::with_capacity(batch.len() * 10);
        for entry in batch {
            params.push(entry.dir_id.into());
            params.push(entry.name_id.into());
            params.push(entry.kind.into());
            params.extend((0..7).map(|index| entry.metadata.get(index).into()));
        }
        tx.prepare_cached(&sql)
            .map_err(|e| e.to_string())?
            .execute(params_from_iter(params))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn load_existing_index_entries(
    conn: &Connection,
    root_key: &str,
    root_prefix: &str,
    root_prefix_end: &str,
) -> Result<Vec<ExistingIndexEntry<'static>>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT e.dir_id, e.name_id, d.path, s.value, e.kind, e.mtime, e.size,
                    e.allocated_size, e.activity, e.device, e.inode, e.link_count
                 FROM dirs d
             CROSS JOIN entries e INDEXED BY idx_entries_dir ON e.dir_id = d.id
             JOIN strings s ON e.name_id = s.id
             WHERE d.path = ?1 OR (d.path >= ?2 AND d.path < ?3)",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![root_key, root_prefix, root_prefix_end], |row| {
            let dir_id = row.get(0)?;
            let name_id = row.get(1)?;
            let dir: String = row.get(2)?;
            let name: String = row.get(3)?;
            let kind = row.get(4)?;
            let mtime = row.get(5)?;
            let size = row.get(6)?;
            let allocated_size = row.get(7)?;
            let activity = row.get(8)?;
            let device = row.get(9)?;
            let inode = row.get(10)?;
            let link_count = row.get(11)?;
            let path = if dir == "/" {
                format!("/{name}")
            } else {
                format!("{dir}/{name}")
            };
            Ok(ExistingIndexEntry {
                dir_id,
                name_id,
                path: Cow::Owned(path),
                kind,
                metadata: IndexMetadata::new([
                    mtime,
                    size,
                    allocated_size,
                    activity,
                    device,
                    inode,
                    link_count,
                ]),
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(crate) fn compare_index_entry(
    path_a: &str,
    kind_a: i64,
    path_b: &str,
    kind_b: i64,
) -> CmpOrdering {
    path_a.cmp(path_b).then_with(|| kind_a.cmp(&kind_b))
}

pub(crate) fn sort_and_dedup_scanned_index_entries(entries: &mut Vec<ScannedIndexEntry>) {
    crate::app::index::workers::sort_unstable_by(entries, |a, b| {
        compare_index_entry(&a.path, a.kind, &b.path, b.kind)
    });
    entries.dedup_by(|current, previous| {
        current.path == previous.path && current.kind == previous.kind
    });
}

pub(crate) fn diff_index_entries(
    scanned: &[ScannedIndexEntry],
    existing: &[ExistingIndexEntry<'_>],
) -> (Vec<usize>, Vec<usize>, Vec<(usize, usize)>) {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut updated = Vec::new();
    let (mut scan_idx, mut existing_idx) = (0, 0);

    while scan_idx < scanned.len() && existing_idx < existing.len() {
        match compare_index_entry(
            &scanned[scan_idx].path,
            scanned[scan_idx].kind,
            &existing[existing_idx].path,
            existing[existing_idx].kind,
        ) {
            CmpOrdering::Less => {
                added.push(scan_idx);
                scan_idx += 1;
            }
            CmpOrdering::Greater => {
                removed.push(existing_idx);
                existing_idx += 1;
            }
            CmpOrdering::Equal => {
                if scanned[scan_idx].metadata != existing[existing_idx].metadata {
                    updated.push((existing_idx, scan_idx));
                }
                scan_idx += 1;
                existing_idx += 1;
            }
        }
    }
    added.extend(scan_idx..scanned.len());
    removed.extend(existing_idx..existing.len());
    (removed, added, updated)
}

pub(crate) fn delete_index_entries(
    tx: &rusqlite::Transaction<'_>,
    existing: &[ExistingIndexEntry<'_>],
    entry_indices: &[usize],
) -> Result<(), String> {
    for batch in entry_indices.chunks(INDEX_INSERT_BATCH_SIZE) {
        let placeholders = std::iter::repeat_n("(?, ?, ?)", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("DELETE FROM entries WHERE (dir_id, name_id, kind) IN ({placeholders})");
        let values = batch.iter().flat_map(|index| {
            let entry = &existing[*index];
            [entry.dir_id, entry.name_id, entry.kind]
        });
        tx.prepare_cached(&sql)
            .map_err(|e| e.to_string())?
            .execute(params_from_iter(values))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn update_index_entries_metadata(
    tx: &rusqlite::Transaction<'_>,
    existing: &[ExistingIndexEntry<'_>],
    scanned: &[ScannedIndexEntry],
    updates: &[(usize, usize)],
) -> Result<(), String> {
    let mut stmt = tx
        .prepare_cached(
            "UPDATE entries
             SET mtime = ?1, size = ?2, allocated_size = ?3, activity = ?4,
                 device = ?5, inode = ?6, link_count = ?7
             WHERE dir_id = ?8 AND name_id = ?9 AND kind = ?10",
        )
        .map_err(|e| e.to_string())?;
    for &(existing_idx, scanned_idx) in updates {
        let old = &existing[existing_idx];
        let new = &scanned[scanned_idx];
        stmt.execute(params![
            new.metadata.mtime(),
            new.metadata.size(),
            new.metadata.allocated_size(),
            new.metadata.activity(),
            new.metadata.device(),
            new.metadata.inode(),
            new.metadata.link_count(),
            old.dir_id,
            old.name_id,
            old.kind,
        ])
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn apply_index_metadata_updates(
    existing: &mut [ExistingIndexEntry<'_>],
    scanned: &[ScannedIndexEntry],
    updates: &[(usize, usize)],
) {
    for &(existing_idx, scanned_idx) in updates {
        let old = &mut existing[existing_idx];
        let new = &scanned[scanned_idx];
        old.metadata = new.metadata;
    }
}

pub(crate) fn get_or_insert_index_id(
    select: &mut rusqlite::Statement<'_>,
    insert: &mut rusqlite::Statement<'_>,
    cache: &mut HashMap<String, i64>,
    value: &str,
) -> Result<i64, String> {
    if let Some(id) = cache.get(value) {
        return Ok(*id);
    }
    let id = match select.query_row([value], |row| row.get(0)) {
        Ok(id) => id,
        Err(rusqlite::Error::QueryReturnedNoRows) => insert
            .query_row([value], |row| row.get(0))
            .map_err(|e| e.to_string())?,
        Err(error) => return Err(error.to_string()),
    };
    cache.insert(value.to_string(), id);
    Ok(id)
}

pub(crate) fn incremental_change_limit(existing_len: usize, scanned_len: usize) -> usize {
    let proportional = existing_len
        .max(scanned_len)
        .div_ceil(INDEX_INCREMENTAL_CHANGE_DIVISOR);
    proportional.clamp(1_024, INDEX_INCREMENTAL_MAX_CHANGES)
}
