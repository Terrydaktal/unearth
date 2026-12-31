use super::*;

fn needs_recursive_indexed_dirsize(opts: &Options) -> bool {
    opts.sizes
        || opts.long_extended
        || matches!(opts.sort_field, Some(SortField::Size) if !opts.no_recurse)
}

/// Populate the presentation cache from a clean watcher-backed index.
///
/// A missing regular-file size makes a subtree unsafe to aggregate, so that
/// subtree is deliberately left uncached and the existing filesystem walker
/// remains the fallback.
pub(crate) fn populate_indexed_dirsize_cache(
    conn: &Connection,
    root_key: &str,
    items: &[SearchResult],
    opts: &Options,
    cache: &mut DirStatsCache,
) -> Result<(), String> {
    if !needs_recursive_indexed_dirsize(opts) {
        return Ok(());
    }

    let root_prefix = index_path_prefix(root_key);
    let mut needed_dirs = items
        .iter()
        .filter(|item| should_use_recursive_dirsize(item, opts))
        .map(|item| normalize_dir_key(&item.path))
        .filter(|path| !should_skip_root_size_tree(path))
        .filter(|path| path == root_key || path.starts_with(&root_prefix))
        .collect::<Vec<_>>();
    needed_dirs.sort_unstable();
    needed_dirs.dedup();

    let requests = fsx::hierarchy::PathRequests::new(needed_dirs.into_iter().map(PathBuf::from));
    let mut totals = vec![[0u64; 3]; requests.len()];
    let logical_stats_ready = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM index_meta WHERE key='dir_stats_version' AND value='2')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);
    let sql = if logical_stats_ready {
        "SELECT d.path,
             CASE WHEN stats.dir_id IS NULL OR stats.logical_overflow THEN
                 (SELECT COALESCE(SUM(CASE WHEN e.kind=0 THEN e.size ELSE 0 END), 0)
                  FROM entries e INDEXED BY idx_entries_dir WHERE e.dir_id=d.id)
             ELSE stats.logical_size END,
             CASE WHEN stats.dir_id IS NULL THEN
                 (SELECT COUNT(*) FROM entries e INDEXED BY idx_entries_dir WHERE e.dir_id=d.id AND e.kind=0)
             ELSE stats.logical_files END,
             CASE WHEN stats.dir_id IS NULL THEN
                 (SELECT COUNT(*) FROM entries e INDEXED BY idx_entries_dir WHERE e.dir_id=d.id AND e.kind=0 AND e.size IS NULL)
             ELSE stats.missing_logical_sizes END
             FROM dirs d LEFT JOIN dir_stats stats ON stats.dir_id=d.id
             WHERE d.path=?1 OR (d.path>=?2 AND d.path<?3)"
    } else {
        "SELECT d.path,
                 COALESCE(SUM(CASE WHEN e.kind = 0 THEN e.size ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN e.kind = 0 THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN e.kind = 0 AND e.size IS NULL THEN 1 ELSE 0 END), 0)
             FROM dirs d
             LEFT JOIN entries e INDEXED BY idx_entries_dir ON e.dir_id = d.id
             WHERE d.path = ?1 OR (d.path >= ?2 AND d.path < ?3)
             GROUP BY d.id"
    };
    let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;

    for (_, path) in requests.roots() {
        let path = path.to_str().expect("index paths are encoded UTF-8");
        let prefix = index_path_prefix(path);
        let prefix_end = format!("{}0", prefix.trim_end_matches('/'));
        let mut rows = stmt
            .query(rusqlite::params![path, prefix, prefix_end])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let parent = row
                .get_ref(0)
                .map_err(|e| e.to_string())?
                .as_str()
                .map_err(|e| e.to_string())?;
            let Some(id) = requests.owner(Path::new(parent)) else {
                continue;
            };
            for (column, acc) in totals[id].iter_mut().enumerate() {
                let value: i64 = row.get(column + 1).map_err(|e| e.to_string())?;
                let value = u64::try_from(value).map_err(|_| "invalid indexed directory total")?;
                *acc = acc
                    .checked_add(value)
                    .ok_or("indexed directory total overflow")?;
            }
        }
    }
    let mut overflow = false;
    requests.fold_children(|parent, child| {
        let additions = totals[child];
        for (acc, value) in totals[parent].iter_mut().zip(additions) {
            overflow |= fsx::overflow::checked_add_u64(acc, value);
        }
    });
    if overflow {
        return Err("indexed directory total overflow".into());
    }
    for (id, path) in requests.paths() {
        let [bytes, files, missing_sizes] = totals[id];
        if missing_sizes != 0 {
            continue;
        }
        let path = path
            .to_str()
            .expect("index paths are encoded UTF-8")
            .to_owned();
        let stats = DirStats {
            files,
            bytes,
            human: format_size_iec(bytes),
        };
        cache.bytes_map.insert(path.clone(), bytes);
        cache.map.insert(path, stats);
    }
    Ok(())
}
