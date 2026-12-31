use super::*;

pub(crate) fn write_manifest_from_existing(
    root_key: &str,
    fingerprint: &str,
    entries: &[ExistingIndexEntry<'_>],
) -> Result<(), String> {
    let (path, tmp, mut writer) = begin_index_manifest(root_key, fingerprint, entries.len())?;
    for entry in entries {
        write_index_manifest_record(
            &mut writer,
            &PendingIndexEntry {
                dir_id: entry.dir_id,
                name_id: entry.name_id,
                kind: entry.kind,
                metadata: entry.metadata,
            },
            &entry.path,
        )?;
    }
    finish_index_manifest(path, tmp, writer)
}

pub(crate) fn write_manifest_from_scanned(
    root_key: &str,
    fingerprint: &str,
    scanned: &[ScannedIndexEntry],
    entries: &[PendingIndexEntry],
) -> Result<(), String> {
    if scanned.len() != entries.len() {
        return Err("manifest entry count mismatch".to_string());
    }
    let (path, tmp, mut writer) = begin_index_manifest(root_key, fingerprint, scanned.len())?;
    for (scanned, entry) in scanned.iter().zip(entries) {
        write_index_manifest_record(&mut writer, entry, &scanned.path)?;
    }
    finish_index_manifest(path, tmp, writer)
}

pub(crate) fn write_incremental_manifest(
    root_key: &str,
    fingerprint: &str,
    scanned: &[ScannedIndexEntry],
    existing: &[ExistingIndexEntry<'_>],
    added: &HashMap<usize, PendingIndexEntry>,
) -> Result<(), String> {
    let (path, tmp, mut writer) = begin_index_manifest(root_key, fingerprint, scanned.len())?;
    let mut existing_idx = 0;
    for (scan_idx, scanned_entry) in scanned.iter().enumerate() {
        if let Some(entry) = added.get(&scan_idx) {
            write_index_manifest_record(&mut writer, entry, &scanned_entry.path)?;
            continue;
        }
        while existing_idx < existing.len()
            && compare_index_entry(
                &existing[existing_idx].path,
                existing[existing_idx].kind,
                &scanned_entry.path,
                scanned_entry.kind,
            ) == CmpOrdering::Less
        {
            existing_idx += 1;
        }
        let Some(entry) = existing.get(existing_idx) else {
            return Err("incremental manifest lost an unchanged entry".to_string());
        };
        if compare_index_entry(
            &entry.path,
            entry.kind,
            &scanned_entry.path,
            scanned_entry.kind,
        ) != CmpOrdering::Equal
        {
            return Err("incremental manifest entry mismatch".to_string());
        }
        write_index_manifest_record(
            &mut writer,
            &PendingIndexEntry {
                dir_id: entry.dir_id,
                name_id: entry.name_id,
                kind: entry.kind,
                metadata: entry.metadata,
            },
            &scanned_entry.path,
        )?;
        existing_idx += 1;
    }
    finish_index_manifest(path, tmp, writer)
}

pub(crate) fn read_index_delta(
    root_key: &str,
    fingerprint: &str,
) -> Result<BTreeMap<(String, i64), IndexDeltaEntry>, String> {
    let Some(path) = index_delta_path(root_key) else {
        return Ok(BTreeMap::new());
    };
    let Ok(bytes) = fs::read(path) else {
        return Ok(BTreeMap::new());
    };
    if bytes.get(..8) != Some(INDEX_DELTA_MAGIC) {
        return Err("unsupported index delta version".to_string());
    }
    let mut cursor = 8;
    if read_string_bytes(&bytes, &mut cursor)? != root_key {
        return Err("index delta root mismatch".to_string());
    }
    if read_string_bytes(&bytes, &mut cursor)? != fingerprint {
        return Err("index delta fingerprint mismatch".to_string());
    }
    let _all_count = read_u64_bytes(&bytes, &mut cursor)?;
    let _file_count = read_u64_bytes(&bytes, &mut cursor)?;
    let _dir_count = read_u64_bytes(&bytes, &mut cursor)?;
    let count = usize::try_from(read_u64_bytes(&bytes, &mut cursor)?)
        .map_err(|_| "index delta is too large".to_string())?;
    let mut entries = BTreeMap::new();
    for _ in 0..count {
        let added = *bytes
            .get(cursor)
            .ok_or_else(|| "truncated index delta action".to_string())?
            != 0;
        cursor += 1;
        let dir_id = read_i64_bytes(&bytes, &mut cursor)?;
        let name_id = read_i64_bytes(&bytes, &mut cursor)?;
        let kind = *bytes
            .get(cursor)
            .ok_or_else(|| "truncated index delta kind".to_string())? as i64;
        cursor += 1;
        let path = read_string_bytes(&bytes, &mut cursor)?.to_string();
        entries.insert(
            (path.clone(), kind),
            IndexDeltaEntry {
                added,
                dir_id,
                name_id,
                kind,
                path,
            },
        );
    }
    Ok(entries)
}

pub(crate) fn write_index_delta(
    root_key: &str,
    fingerprint: &str,
    scanned: &[ScannedIndexEntry],
    entries: &BTreeMap<(String, i64), IndexDeltaEntry>,
) -> Result<(), String> {
    if entries.is_empty() {
        remove_index_delta(root_key);
        return Ok(());
    }
    let path = index_delta_path(root_key)
        .ok_or_else(|| "unable to resolve index delta path".to_string())?;
    let tmp = path.with_extension(format!("delta.tmp.{}", unique_temp_tag()));
    let mut writer =
        BufWriter::with_capacity(1024 * 1024, File::create(&tmp).map_err(|e| e.to_string())?);
    writer
        .write_all(INDEX_DELTA_MAGIC)
        .map_err(|e| e.to_string())?;
    write_len_prefixed(&mut writer, root_key)?;
    write_len_prefixed(&mut writer, fingerprint)?;
    let all_count = scanned.len() as u64;
    let file_count = scanned.iter().filter(|entry| entry.kind == 0).count() as u64;
    let dir_count = scanned.iter().filter(|entry| entry.kind == 1).count() as u64;
    for value in [all_count, file_count, dir_count, entries.len() as u64] {
        writer
            .write_all(&value.to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    for entry in entries.values() {
        writer
            .write_all(&[u8::from(entry.added)])
            .map_err(|e| e.to_string())?;
        writer
            .write_all(&entry.dir_id.to_le_bytes())
            .map_err(|e| e.to_string())?;
        writer
            .write_all(&entry.name_id.to_le_bytes())
            .map_err(|e| e.to_string())?;
        writer
            .write_all(&[entry.kind as u8])
            .map_err(|e| e.to_string())?;
        write_len_prefixed(&mut writer, &entry.path)?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    writer.get_ref().sync_all().map_err(|e| e.to_string())?;
    drop(writer);
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    sync_parent_dir(&path)
}

pub(crate) fn remove_index_delta(root_key: &str) {
    if let Some(path) = index_delta_path(root_key) {
        let _ = fs::remove_file(path);
    }
}

pub(super) fn remove_index_sidecars_for_roots(roots: &[String]) {
    for root in roots {
        for path in [
            index_state_path(root, "stamp"),
            index_snapshot_path(root),
            index_manifest_path(root),
            index_delta_path(root),
            index_state_path(root, "snapshot"),
        ]
        .into_iter()
        .flatten()
        {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn rebuild_index_base_sidecars(
    conn: &Connection,
    root_key: &str,
    fingerprint: &str,
) -> Result<(), String> {
    // Readers may briefly see the old base without a delta, but never a new base
    // combined with tombstones that were defined against the old base.
    remove_index_delta(root_key);
    write_index_snapshot_from_db(conn, root_key)?;
    let root_prefix = index_path_prefix(root_key);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let mut entries = load_existing_index_entries(conn, root_key, &root_prefix, &root_prefix_end)?;
    crate::app::index::workers::sort_unstable_by(&mut entries, |a, b| {
        compare_index_entry(&a.path, a.kind, &b.path, b.kind)
    });
    write_manifest_from_existing(root_key, fingerprint, &entries)?;
    Ok(())
}

pub(crate) fn index_sidecars_are_current(root_key: &str, fingerprint: &str) -> bool {
    let snapshot_exists = index_snapshot_path(root_key).is_some_and(|path| path.is_file());
    if !snapshot_exists {
        return false;
    }
    let Ok(Some(mmap)) = open_index_manifest(root_key) else {
        return false;
    };
    if parse_index_manifest(&mmap, root_key, fingerprint).is_err() {
        return false;
    }
    read_index_delta(root_key, fingerprint).is_ok()
}
