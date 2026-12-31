use super::*;

pub(crate) fn write_len_prefixed(writer: &mut impl Write, value: &str) -> Result<(), String> {
    let len = u32::try_from(value.len()).map_err(|_| "index string is too long".to_string())?;
    writer
        .write_all(&len.to_le_bytes())
        .map_err(|e| e.to_string())?;
    writer
        .write_all(value.as_bytes())
        .map_err(|e| e.to_string())
}

pub(crate) fn read_u32_bytes(bytes: &[u8], cursor: &mut usize) -> Result<u32, String> {
    let end = cursor.saturating_add(4);
    let value = bytes
        .get(*cursor..end)
        .ok_or_else(|| "truncated index sidecar".to_string())?;
    *cursor = end;
    Ok(u32::from_le_bytes(value.try_into().unwrap()))
}

pub(crate) fn read_u64_bytes(bytes: &[u8], cursor: &mut usize) -> Result<u64, String> {
    let end = cursor.saturating_add(8);
    let value = bytes
        .get(*cursor..end)
        .ok_or_else(|| "truncated index sidecar".to_string())?;
    *cursor = end;
    Ok(u64::from_le_bytes(value.try_into().unwrap()))
}

pub(crate) fn read_i64_bytes(bytes: &[u8], cursor: &mut usize) -> Result<i64, String> {
    Ok(read_u64_bytes(bytes, cursor)? as i64)
}

pub(crate) fn decode_optional_i64(value: i64) -> Option<i64> {
    (value != i64::MIN).then_some(value)
}

#[cfg(test)]
pub(crate) fn encode_optional_i64(value: Option<i64>) -> i64 {
    value.unwrap_or(i64::MIN)
}

pub(crate) fn read_string_bytes<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
) -> Result<&'a str, String> {
    let len = read_u32_bytes(bytes, cursor)? as usize;
    let end = cursor.saturating_add(len);
    let value = bytes
        .get(*cursor..end)
        .ok_or_else(|| "truncated index sidecar string".to_string())?;
    *cursor = end;
    std::str::from_utf8(value).map_err(|e| e.to_string())
}

pub(crate) fn open_index_manifest(root_key: &str) -> Result<Option<Mmap>, String> {
    let Some(path) = index_manifest_path(root_key) else {
        return Ok(None);
    };
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    // The manifest is replaced atomically and remains immutable while mapped.
    let mmap = unsafe { Mmap::map(&file) }.map_err(|e| e.to_string())?;
    Ok(Some(mmap))
}

pub(crate) fn parse_index_manifest<'a>(
    mmap: &'a Mmap,
    root_key: &str,
    fingerprint: &str,
) -> Result<Vec<ExistingIndexEntry<'a>>, String> {
    let bytes = mmap.as_ref();
    let legacy = bytes.get(..8) == Some(b"UNRMNF04".as_slice());
    if !legacy && bytes.get(..8) != Some(INDEX_MANIFEST_MAGIC) {
        return Err("unsupported index manifest version".to_string());
    }
    let mut cursor = 8;
    if read_string_bytes(bytes, &mut cursor)? != root_key {
        return Err("index manifest root mismatch".to_string());
    }
    if read_string_bytes(bytes, &mut cursor)? != fingerprint {
        return Err("index manifest fingerprint mismatch".to_string());
    }
    let count = usize::try_from(read_u64_bytes(bytes, &mut cursor)?)
        .map_err(|_| "index manifest is too large".to_string())?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let dir_id = read_i64_bytes(bytes, &mut cursor)?;
        let name_id = read_i64_bytes(bytes, &mut cursor)?;
        let kind = *bytes
            .get(cursor)
            .ok_or_else(|| "truncated index manifest kind".to_string())? as i64;
        cursor += 1;
        let presence = if legacy {
            None
        } else {
            let value = *bytes
                .get(cursor)
                .ok_or("truncated index metadata presence")?;
            cursor += 1;
            if value & 0x80 != 0 {
                return Err("invalid index metadata presence".to_string());
            }
            Some(value)
        };
        let mut values = [None; 7];
        for (index, slot) in values.iter_mut().enumerate() {
            let value = read_i64_bytes(bytes, &mut cursor)?;
            *slot = presence.map_or_else(
                || decode_optional_i64(value),
                |bits| (bits & (1 << index) != 0).then_some(value),
            );
        }
        let path = read_string_bytes(bytes, &mut cursor)?;
        entries.push(ExistingIndexEntry {
            dir_id,
            name_id,
            path: Cow::Borrowed(path),
            kind,
            metadata: IndexMetadata::new(values),
        });
    }
    if cursor != bytes.len() {
        return Err("index manifest has trailing data".to_string());
    }
    Ok(entries)
}

pub(crate) fn begin_index_manifest(
    root_key: &str,
    fingerprint: &str,
    count: usize,
) -> Result<(PathBuf, PathBuf, BufWriter<File>), String> {
    let path = index_manifest_path(root_key)
        .ok_or_else(|| "unable to resolve index manifest path".to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "invalid manifest path".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("manifest.tmp.{}", unique_temp_tag()));
    let mut writer =
        BufWriter::with_capacity(1024 * 1024, File::create(&tmp).map_err(|e| e.to_string())?);
    writer
        .write_all(INDEX_MANIFEST_MAGIC)
        .map_err(|e| e.to_string())?;
    write_len_prefixed(&mut writer, root_key)?;
    write_len_prefixed(&mut writer, fingerprint)?;
    writer
        .write_all(&(count as u64).to_le_bytes())
        .map_err(|e| e.to_string())?;
    Ok((path, tmp, writer))
}

pub(crate) fn write_index_manifest_record(
    writer: &mut impl Write,
    entry: &PendingIndexEntry,
    path: &str,
) -> Result<(), String> {
    writer
        .write_all(&entry.dir_id.to_le_bytes())
        .map_err(|e| e.to_string())?;
    writer
        .write_all(&entry.name_id.to_le_bytes())
        .map_err(|e| e.to_string())?;
    writer
        .write_all(&[entry.kind as u8])
        .map_err(|e| e.to_string())?;
    writer
        .write_all(&[entry.metadata.present])
        .map_err(|e| e.to_string())?;
    for value in entry.metadata.values {
        writer
            .write_all(&value.to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    write_len_prefixed(writer, path)
}

pub(crate) fn finish_index_manifest(
    path: PathBuf,
    tmp: PathBuf,
    mut writer: BufWriter<File>,
) -> Result<(), String> {
    writer.flush().map_err(|e| e.to_string())?;
    writer.get_ref().sync_all().map_err(|e| e.to_string())?;
    drop(writer);
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    sync_parent_dir(&path)
}

pub(crate) fn write_index_snapshot_from_db(
    conn: &Connection,
    root_key: &str,
) -> Result<(), String> {
    let snapshot_path = index_snapshot_path(root_key)
        .ok_or_else(|| "unable to resolve the fsx cache directory".to_string())?;
    let parent = snapshot_path
        .parent()
        .ok_or_else(|| "invalid index snapshot path".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp_path = snapshot_path.with_extension(format!("snapshot.tmp.{}", unique_temp_tag()));

    let result = (|| -> Result<(), String> {
        let file = File::create(&tmp_path).map_err(|e| e.to_string())?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        writer
            .write_all(INDEX_SNAPSHOT_MAGIC)
            .map_err(|e| e.to_string())?;
        let root_len = u32::try_from(root_key.len())
            .map_err(|_| "indexed root path is too long".to_string())?;
        writer
            .write_all(&root_len.to_le_bytes())
            .map_err(|e| e.to_string())?;
        writer
            .write_all(root_key.as_bytes())
            .map_err(|e| e.to_string())?;
        let counts_offset = writer.stream_position().map_err(|e| e.to_string())?;
        writer.write_all(&[0u8; 24]).map_err(|e| e.to_string())?;

        let root_prefix = index_path_prefix(root_key);
        let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
        let mut stmt = conn
            .prepare(
                "SELECT d.path, s.value, e.kind
                 FROM dirs d
                 CROSS JOIN entries e INDEXED BY idx_entries_dir ON e.dir_id = d.id
                 JOIN strings s ON e.name_id = s.id
                 WHERE d.path = ?1 OR (d.path >= ?2 AND d.path < ?3)",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(params![root_key, root_prefix, root_prefix_end])
            .map_err(|e| e.to_string())?;
        let mut all_count = 0u64;
        let mut file_count = 0u64;
        let mut dir_count = 0u64;

        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let dir_path: String = row.get(0).map_err(|e| e.to_string())?;
            let name: String = row.get(1).map_err(|e| e.to_string())?;
            let kind: u8 = row.get(2).map_err(|e| e.to_string())?;
            let mut path = if dir_path == "/" {
                format!("/{}", name)
            } else {
                format!("{}/{}", dir_path, name)
            };
            if kind == 1 {
                path.push('/');
                dir_count = dir_count.saturating_add(1);
            } else if kind == 0 {
                file_count = file_count.saturating_add(1);
            }
            all_count = all_count.saturating_add(1);

            let path_len = u32::try_from(path.len())
                .map_err(|_| format!("indexed path is too long: {}", path))?;
            writer.write_all(&[kind]).map_err(|e| e.to_string())?;
            writer
                .write_all(&path_len.to_le_bytes())
                .map_err(|e| e.to_string())?;
            writer
                .write_all(path.as_bytes())
                .map_err(|e| e.to_string())?;
        }

        writer.flush().map_err(|e| e.to_string())?;
        writer
            .seek(SeekFrom::Start(counts_offset))
            .map_err(|e| e.to_string())?;
        for count in [all_count, file_count, dir_count] {
            writer
                .write_all(&count.to_le_bytes())
                .map_err(|e| e.to_string())?;
        }
        writer.flush().map_err(|e| e.to_string())?;
        writer.get_ref().sync_all().map_err(|e| e.to_string())?;
        drop(writer);
        fs::rename(&tmp_path, &snapshot_path).map_err(|e| e.to_string())?;
        fs::set_permissions(&snapshot_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        sync_parent_dir(&snapshot_path)?;
        if let Some(legacy_path) = index_state_path(root_key, "snapshot") {
            if legacy_path != snapshot_path {
                let _ = fs::remove_file(legacy_path);
            }
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

pub(crate) fn rebuild_index_snapshot(root_raw: &str) -> Result<(), String> {
    rebuild_index_snapshot_path(Path::new(&expand_home_path(root_raw)))
}

pub(crate) fn rebuild_index_snapshot_path(root_raw: &Path) -> Result<(), String> {
    let root_key = normalize_index_root_path(root_raw)?;
    let conn = open_index_db_for_search()?;
    if !index_root_is_known(&conn, &root_key)? {
        return Err(format!(
            "'{}' is not present in the unearth index",
            root_key
        ));
    }
    let fingerprint_key = index_fingerprint_key(&root_key);
    let fingerprint = index_fingerprint_value(&conn, &fingerprint_key)?
        .ok_or_else(|| format!("'{}' has no committed fingerprint", root_key))?;
    rebuild_index_base_sidecars(&conn, &root_key, &fingerprint)
}
