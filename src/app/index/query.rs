use super::super::presentation::{
    cache_raw_record_path, can_stream_direct, can_stream_rendered, escape_terminal_text,
    final_transform_with_dirsizes, preliminary_path_sort_needed, render_styled_path, style_enabled,
    RenderCache, RenderContext,
};
use super::super::streaming::StreamingWriter;
use super::*;
use regex::RegexBuilder;
use std::io::{self, BufReader, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;

const QUERY_CONSUMER_STOP: &str = "unearth query consumer stopped after limit";
const DAEMON_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);

fn daemon_handshake_timeout(search_timeout: Option<Duration>) -> Duration {
    // Bound negotiation independently of the optional search deadline. Once the
    // daemon has accepted the request, an unlimited query must be allowed to
    // finish even when finding its first match (or no matches) takes longer.
    search_timeout
        .filter(|timeout| !timeout.is_zero())
        .unwrap_or(DAEMON_HANDSHAKE_TIMEOUT)
}

fn configure_daemon_result_timeout(
    reader: &BufReader<UnixStream>,
    search_timeout: Option<Duration>,
) -> io::Result<()> {
    reader.get_ref().set_read_timeout(search_timeout)
}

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
            let parent: String = row.get(0).map_err(|e| e.to_string())?;
            let Some(id) = requests.owner(Path::new(&parent)) else {
                continue;
            };
            for column in 0..3 {
                let value: i64 = row.get(column + 1).map_err(|e| e.to_string())?;
                let value = u64::try_from(value).map_err(|_| "invalid indexed directory total")?;
                totals[id][column] = totals[id][column]
                    .checked_add(value)
                    .ok_or("indexed directory total overflow")?;
            }
        }
    }
    let mut overflow = false;
    requests.fold_children(|parent, child| {
        for column in 0..3 {
            let value = totals[child][column];
            overflow |= fsx::overflow::checked_add_u64(&mut totals[parent][column], value);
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

pub(crate) fn write_binary_path_record<W: Write>(
    writer: &mut W,
    path: &str,
    path_encoded: bool,
) -> io::Result<()> {
    // SQLite stores lossless paths as escaped UTF-8 keys. Binary consumers
    // expect the original OS bytes, not the database representation.
    let decoded = path_encoded.then(|| fsx::decode_lossless_path(path));
    let bytes = decoded
        .as_deref()
        .map(|path| path.as_os_str().as_bytes())
        .unwrap_or_else(|| path.as_bytes());
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "path too long"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(bytes)
}
pub(crate) fn path_has_hidden_component_below(path: &str, root: &str) -> bool {
    let path = path.trim_end_matches('/');
    let root = root.trim_end_matches('/');
    let relative = path
        .strip_prefix(root)
        .unwrap_or(path)
        .trim_start_matches('/');
    relative
        .split('/')
        .any(|part| part.len() > 1 && part.starts_with('.'))
}

pub(crate) fn indexed_root_from_opts(
    opts: &Options,
    content_spec: Option<&ContainsAllSpec>,
) -> Result<(PathBuf, Vec<String>), String> {
    if let Some(spec) = content_spec {
        return Ok((spec.root.clone(), spec.terms.clone()));
    }
    let mut terms = opts.positional.clone();
    let raw_terms = if opts.positional_os.len() == opts.positional.len() {
        Some(opts.positional_os.as_slice())
    } else {
        None
    };
    let root = if terms.len() > 1 {
        let last = terms.last().cloned().unwrap();
        let last_path = raw_terms
            .and_then(|values| values.last())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(expand_home_path(&last)));
        if is_implicit_content_path_token(&last) || last_path.is_dir() {
            terms.pop();
            last_path
        } else {
            PathBuf::from(".")
        }
    } else {
        PathBuf::from(".")
    };
    if terms.is_empty() {
        return Err("--index requires at least one search term".to_string());
    }
    Ok((root, terms))
}

pub(crate) fn recent_query_from_opts(opts: &Options) -> Result<(PathBuf, Vec<String>), String> {
    if let Some(path) = opts.path_override.as_deref() {
        return Ok((
            opts.path_override_os
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(expand_home_path(path))),
            opts.positional.clone(),
        ));
    }
    let mut terms = opts.positional.clone();
    let root = terms.last().and_then(|token| {
        let raw = (opts.positional_os.len() == opts.positional.len())
            .then(|| PathBuf::from(opts.positional_os.last().expect("matching raw operand")));
        if is_implicit_content_path_token(token) || raw.as_ref().is_some_and(|path| path.is_dir()) {
            Some(raw.unwrap_or_else(|| PathBuf::from(expand_home_path(token))))
        } else {
            None
        }
    });
    if root.is_some() {
        terms.pop();
    }
    Ok((root.unwrap_or_else(|| PathBuf::from(".")), terms))
}

pub(crate) fn recent_refresh_threads(opts: &Options, root: &Path) -> usize {
    if opts.threads_explicit {
        return opts.threads_override;
    }
    let default = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(opts.threads_override)
        .clamp(1, 16);
    scan_threads_for_root(opts, root, default)
}

/// A global activity cursor wins for broad roots and small limits, but can
/// read the entire index to find a single old file below a tiny subtree.
/// Bound both probes: even a tree of empty directories or one huge leaf
/// cannot turn plan selection itself into a full scan.
fn prefer_local_recent_plan(
    conn: &Connection,
    root: &str,
    prefix: &str,
    end: &str,
) -> Result<bool, String> {
    if root == "/" {
        return Ok(false);
    }
    let mut dirs = conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM dirs WHERE path>=?1 AND path<?2 LIMIT 1 OFFSET 31)",
        )
        .map_err(|e| e.to_string())?;
    if dirs
        .query_row([prefix, end], |r| r.get::<_, bool>(0))
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    conn.prepare_cached(
        "SELECT NOT EXISTS(
        SELECT 1 FROM dirs d CROSS JOIN entries e INDEXED BY idx_entries_dir ON e.dir_id=d.id
        WHERE d.path=?1 OR (d.path>=?2 AND d.path<?3) LIMIT 1 OFFSET 511
    )",
    )
    .map_err(|e| e.to_string())?
    .query_row([root, prefix, end], |r| r.get(0))
    .map_err(|e| e.to_string())
}

fn recent_query_base(local: bool) -> String {
    let from = if local {
        "dirs d CROSS JOIN entries e INDEXED BY idx_entries_dir_kind_activity ON e.dir_id=d.id"
    } else {
        "entries e INDEXED BY idx_entries_kind_activity JOIN dirs d ON e.dir_id=d.id"
    };
    format!(
        "SELECT d.path, s.value, e.activity, e.size FROM {from}
        JOIN strings s ON e.name_id=s.id
        WHERE e.kind=? AND e.activity IS NOT NULL AND (d.path=? OR (d.path>=? AND d.path<?))"
    )
}

// The original global index is (kind, activity DESC, rowid ASC). Preserve
// which equal-timestamp rows win the per-kind limit for either scan direction.
fn recent_order_sql(order: SortOrder) -> &'static str {
    match order {
        SortOrder::Asc => " ORDER BY e.activity ASC, e.rowid DESC",
        SortOrder::Desc => " ORDER BY e.activity DESC, e.rowid ASC",
    }
}

pub(crate) fn run_recent_indexed(
    opts: &Options,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
) -> Result<SearchRun, String> {
    if let Some(expired) = immediate_timeout(opts) {
        return Ok(expired);
    }
    let prepared = SearchDatabase::open(recent_query_from_opts(opts)?)?;
    let live = watch_state_covers_root(&prepared.conn, &prepared.root_key)?;
    if live {
        if let Some(result) = run_indexed_via_daemon(opts, &prepared, cache, colors)? {
            return Ok(result);
        }
    }
    let SearchDatabase {
        root_key,
        terms,
        conn,
        ..
    } = prepared;
    let limit = opts
        .recent_limit
        .ok_or_else(|| "--recent requires a positive integer".to_string())?;
    let root_prefix = index_path_prefix(&root_key);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let covering_root = covering_index_root(&conn, &root_key)?;
    let refresh_root = covering_root.as_deref().unwrap_or(&root_key).to_string();
    // A failed socket attempt can span a watcher transition.
    let live = live && watch_state_covers_root(&conn, &root_key)?;
    let conn = if live {
        conn
    } else {
        drop(conn);
        let mut refresh_opts = opts.clone();
        refresh_opts.threads_override = recent_refresh_threads(opts, Path::new(&refresh_root));
        // Already resolved for this root, including any explicit override.
        refresh_opts.threads_explicit = true;
        refresh_index_root(&refresh_root, &refresh_opts)?;
        open_index_db_for_search()?
    };
    let fts_ready = index_search_is_ready(&conn);
    let mut regexes = Vec::with_capacity(terms.len());
    for term in &terms {
        let parsed = parse_name_pattern(term, opts.regex_mode);
        regexes.push(
            RegexBuilder::new(&parsed.regex)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {}", e))?,
        );
    }

    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let order = opts.sort_order.unwrap_or(SortOrder::Desc);
    let base_name_expr = "lower(s.value)";
    let full_path_expr =
        "lower((CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END)";
    let sql_field_expr = if opts.force_full {
        full_path_expr
    } else {
        base_name_expr
    };
    let mut sql = recent_query_base(prefer_local_recent_plan(
        &conn,
        &root_key,
        &root_prefix,
        &root_prefix_end,
    )?);
    let mut term_params = Vec::<String>::new();
    for term in &terms {
        if let Some((condition, extra_params)) = sql_prefilter_for_term(
            term,
            opts.regex_mode,
            opts.case_sensitive,
            opts.force_full,
            sql_field_expr,
            fts_ready,
        ) {
            sql.push_str(" AND (");
            sql.push_str(&condition);
            sql.push(')');
            term_params.extend(extra_params);
        }
    }
    sql.push_str(recent_order_sql(order));
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;

    let kinds: &[i64] = if opts.force_file {
        &[0]
    } else if opts.force_dir {
        &[1]
    } else {
        &[0, 1, 2]
    };
    let mut results = Vec::with_capacity(limit.saturating_mul(kinds.len()));
    for &kind in kinds {
        if limit == 0 {
            continue;
        }
        let mut visible_for_kind = 0usize;
        {
            let mut query_params = Vec::<rusqlite::types::Value>::with_capacity(
                4usize.saturating_add(term_params.len()),
            );
            query_params.push(kind.into());
            query_params.push(root_key.clone().into());
            query_params.push(root_prefix.clone().into());
            query_params.push(root_prefix_end.clone().into());
            query_params.extend(term_params.iter().cloned().map(Into::into));
            let rows = stmt
                .query_map(params_from_iter(query_params.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;

            for row in rows {
                let (dir_path, name, activity, size) = row.map_err(|e| e.to_string())?;
                let mut path = if dir_path == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", dir_path, name)
                };
                if kind == 1 {
                    path.push('/');
                }
                if is_root_index_excluded_path(&root_key, &path) {
                    continue;
                }
                if opts.visible_only && path_has_hidden_component_below(&path, &root_key) {
                    continue;
                }
                let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                let matched = if opts.force_full {
                    regexes.iter().all(|regex| regex.is_match(&path))
                } else {
                    regexes.iter().all(|regex| regex.is_match(base))
                };
                if !matched
                    || (opts.force_full
                        && regexes.len() > 1
                        && !regexes.iter().any(|regex| regex.is_match(base)))
                {
                    continue;
                }
                results.push(SearchResult {
                    path,
                    path_encoded: true,
                    is_dir: kind == 1,
                    is_symlink: kind == 2,
                    metadata: None,
                    indexed_activity_nanos: activity,
                    indexed_size: size.and_then(|value| u64::try_from(value).ok()),
                });
                visible_for_kind += 1;
                if visible_for_kind >= limit {
                    break;
                }
            }
        }
    }
    results.sort_unstable_by(|a, b| {
        let a_activity = a.indexed_activity_nanos.unwrap_or(0);
        let b_activity = b.indexed_activity_nanos.unwrap_or(0);
        match order {
            SortOrder::Asc => a_activity
                .cmp(&b_activity)
                .then_with(|| a.is_dir.cmp(&b.is_dir))
                .then_with(|| a.path.cmp(&b.path)),
            SortOrder::Desc => b_activity
                .cmp(&a_activity)
                .then_with(|| a.is_dir.cmp(&b.is_dir))
                .then_with(|| a.path.cmp(&b.path)),
        }
    });
    results.truncate(limit);

    Ok(SearchRun {
        lines: final_transform_with_dirsizes(
            results,
            opts,
            use_style,
            stdout_is_tty,
            colors,
            cache,
            None,
            |items, cache| {
                if live {
                    let _ = populate_indexed_dirsize_cache(&conn, &root_key, items, opts, cache);
                }
            },
        ),
        timed_out: false,
        incomplete: false,
    })
}

#[cfg(feature = "watcher")]
pub(crate) fn query_recent_rows<F>(
    opts: &Options,
    conn: &Connection,
    mut emit: F,
) -> Result<(), String>
where
    F: FnMut(SearchResult) -> Result<(), String>,
{
    let limit = opts
        .recent_limit
        .ok_or_else(|| "--recent requires a positive integer".to_string())?;
    let (root_raw, terms) = recent_query_from_opts(opts)?;
    let root = fs::canonicalize(&root_raw).map_err(|e| e.to_string())?;
    let root_key = normalize_index_dir(&root);
    let root_prefix = index_path_prefix(&root_key);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let fts_ready = index_search_is_ready(conn);
    let mut regexes = Vec::with_capacity(terms.len());
    for term in &terms {
        let parsed = parse_name_pattern(term, opts.regex_mode);
        regexes.push(
            RegexBuilder::new(&parsed.regex)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {}", e))?,
        );
    }
    let order = opts.sort_order.unwrap_or(SortOrder::Desc);
    let base_name_expr = "lower(s.value)";
    let full_path_expr =
        "lower((CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END)";
    let sql_field_expr = if opts.force_full {
        full_path_expr
    } else {
        base_name_expr
    };
    let mut sql = recent_query_base(prefer_local_recent_plan(
        conn,
        &root_key,
        &root_prefix,
        &root_prefix_end,
    )?);
    let mut term_params = Vec::<String>::new();
    for term in &terms {
        if let Some((condition, extra_params)) = sql_prefilter_for_term(
            term,
            opts.regex_mode,
            opts.case_sensitive,
            opts.force_full,
            sql_field_expr,
            fts_ready,
        ) {
            sql.push_str(" AND (");
            sql.push_str(&condition);
            sql.push(')');
            term_params.extend(extra_params);
        }
    }
    sql.push_str(recent_order_sql(order));
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let kinds: &[i64] = if opts.force_file {
        &[0]
    } else if opts.force_dir {
        &[1]
    } else {
        &[0, 1, 2]
    };
    for &kind in kinds {
        if limit == 0 {
            continue;
        }
        let mut visible_for_kind = 0usize;
        {
            let mut query_params = Vec::<rusqlite::types::Value>::with_capacity(
                4usize.saturating_add(term_params.len()),
            );
            query_params.push(kind.into());
            query_params.push(root_key.clone().into());
            query_params.push(root_prefix.clone().into());
            query_params.push(root_prefix_end.clone().into());
            query_params.extend(term_params.iter().cloned().map(Into::into));
            let rows = stmt
                .query_map(params_from_iter(query_params.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (dir_path, name, activity, size) = row.map_err(|e| e.to_string())?;
                let mut path = if dir_path == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", dir_path, name)
                };
                if kind == 1 {
                    path.push('/');
                }
                if is_root_index_excluded_path(&root_key, &path) {
                    continue;
                }
                if opts.visible_only && path_has_hidden_component_below(&path, &root_key) {
                    continue;
                }
                let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                let matched = if opts.force_full {
                    regexes.iter().all(|regex| regex.is_match(&path))
                } else {
                    regexes.iter().all(|regex| regex.is_match(base))
                };
                if !matched
                    || (opts.force_full
                        && regexes.len() > 1
                        && !regexes.iter().any(|regex| regex.is_match(base)))
                {
                    continue;
                }
                emit(SearchResult {
                    path,
                    path_encoded: true,
                    is_dir: kind == 1,
                    is_symlink: kind == 2,
                    metadata: None,
                    indexed_activity_nanos: activity,
                    indexed_size: size.and_then(|value| u64::try_from(value).ok()),
                })?;
                visible_for_kind += 1;
                if visible_for_kind >= limit {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(feature = "watcher")]
pub(crate) fn query_indexed_rows<F>(
    opts: &Options,
    content_spec: Option<&ContainsAllSpec>,
    conn: &Connection,
    mut emit: F,
) -> Result<(), String>
where
    F: FnMut(SearchResult) -> Result<(), String>,
{
    let (root_raw, terms) = indexed_root_from_opts(opts, content_spec)?;
    let root = fs::canonicalize(&root_raw).map_err(|e| e.to_string())?;
    let root_key = normalize_index_dir(&root);
    let root_prefix = index_path_prefix(&root_key);
    let mut type_flag = if opts.force_dir {
        Some(TypeFlag::Dir)
    } else if opts.force_file {
        Some(TypeFlag::File)
    } else {
        None
    };
    let mut regexes = Vec::new();
    for term in &terms {
        let parsed = parse_name_pattern(term, opts.regex_mode);
        if parsed.type_flag == Some(TypeFlag::Dir) && !opts.force_file {
            type_flag = Some(TypeFlag::Dir);
        }
        regexes.push(
            RegexBuilder::new(&parsed.regex)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {}", e))?,
        );
    }
    let fts_ready = index_search_is_ready(conn);
    let base_name_expr = "lower(s.value)";
    let full_path_expr =
        "lower((CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END)";
    let sql_field_expr = if opts.force_full {
        full_path_expr
    } else {
        base_name_expr
    };
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let mut sql = String::from(
        "SELECT d.path, s.value, e.kind, e.mtime, e.size, e.activity
         FROM entries e
         JOIN dirs d ON e.dir_id = d.id
         JOIN strings s ON e.name_id = s.id
         WHERE (d.path = ? OR (d.path >= ? AND d.path < ?))",
    );
    let mut sql_params = vec![root_key.clone(), root_prefix.clone(), root_prefix_end];
    match type_flag {
        Some(TypeFlag::Dir) => sql.push_str(" AND e.kind = 1"),
        Some(TypeFlag::File) => sql.push_str(" AND e.kind != 1"),
        None => {}
    }
    for term in &terms {
        if let Some((condition, extra_params)) = sql_prefilter_for_term(
            term,
            opts.regex_mode,
            opts.case_sensitive,
            opts.force_full,
            sql_field_expr,
            fts_ready,
        ) {
            sql.push_str(" AND ");
            sql.push('(');
            sql.push_str(&condition);
            sql.push(')');
            sql_params.extend(extra_params);
        }
    }
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params_from_iter(sql_params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    for row in rows {
        let (dir_path, name, kind, mtime, size, activity) = row.map_err(|e| e.to_string())?;
        let is_dir = kind == 1;
        let is_symlink = kind == 2;
        if matches!(type_flag, Some(TypeFlag::Dir)) && !is_dir {
            continue;
        }
        if matches!(type_flag, Some(TypeFlag::File)) && is_dir {
            continue;
        }
        let mut path = if dir_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", dir_path, name)
        };
        if is_dir {
            path.push('/');
        }
        if is_root_index_excluded_path(&root_key, &path) {
            continue;
        }
        if opts.visible_only && path_has_hidden_component_below(&path, &root_key) {
            continue;
        }
        let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let matched = if opts.force_full {
            regexes.iter().all(|regex| regex.is_match(&path))
        } else {
            regexes.iter().all(|regex| regex.is_match(base))
        };
        if !matched
            || (opts.force_full
                && regexes.len() > 1
                && !regexes.iter().any(|regex| regex.is_match(base)))
        {
            continue;
        }
        emit(SearchResult {
            path,
            path_encoded: true,
            is_dir,
            is_symlink,
            metadata: None,
            indexed_activity_nanos: activity.or(mtime),
            indexed_size: size.and_then(|value| u64::try_from(value).ok()),
        })?;
    }
    Ok(())
}

pub(crate) fn begin_query_results(
    stream: UnixStream,
) -> Result<Option<BufReader<UnixStream>>, String> {
    let mut reader = BufReader::new(stream);
    let mut magic = [0u8; 8];
    if reader.read_exact(&mut magic).is_err() || &magic != QUERY_RESPONSE_MAGIC {
        return Ok(None);
    }
    let mut status = [0u8; 1];
    if reader.read_exact(&mut status).is_err() {
        return Ok(None);
    }
    if status[0] != 0 {
        return Err(read_query_string(&mut reader)?);
    }
    Ok(Some(reader))
}

pub(crate) fn read_query_results<F>(
    reader: &mut BufReader<UnixStream>,
    mut emit: F,
) -> Result<(), String>
where
    F: FnMut(SearchResult) -> Result<(), String>,
{
    read_query_results_with_readiness(reader, |result, _| emit(result))
}

/// Test only the bytes already buffered: filling the buffer here could itself
/// block and hide output from all preceding records behind a partial next frame.
fn next_query_frame_is_buffered(reader: &BufReader<UnixStream>) -> bool {
    let buffered = reader.buffer();
    let Some(length_bytes) = buffered.get(..4) else {
        return false;
    };
    let length = u32::from_le_bytes(length_bytes.try_into().expect("four-byte frame length"));
    buffered.len() - 4 >= length as usize
}

fn read_query_results_with_readiness<F>(
    reader: &mut BufReader<UnixStream>,
    mut emit: F,
) -> Result<(), String>
where
    F: FnMut(SearchResult, bool) -> Result<(), String>,
{
    loop {
        let mut length = [0u8; 4];
        reader.read_exact(&mut length).map_err(|e| e.to_string())?;
        let length = u32::from_le_bytes(length) as usize;
        if length == 0 {
            break;
        }
        if !(17..=QUERY_MAX_FRAME).contains(&length) {
            return Err("invalid fsxd query result frame".to_string());
        }
        let mut frame = vec![0u8; length];
        reader.read_exact(&mut frame).map_err(|e| e.to_string())?;
        let is_dir = frame[0] & 1 != 0;
        let is_symlink = frame[0] & 2 != 0;
        let activity = i64::from_le_bytes(
            frame[1..9]
                .try_into()
                .map_err(|_| "invalid activity field".to_string())?,
        );
        let size = i64::from_le_bytes(
            frame[9..17]
                .try_into()
                .map_err(|_| "invalid size field".to_string())?,
        );
        let path = String::from_utf8(frame[17..].to_vec()).map_err(|e| e.to_string())?;
        emit(
            SearchResult {
                path,
                path_encoded: true,
                is_dir,
                is_symlink,
                metadata: None,
                indexed_activity_nanos: (activity != i64::MIN).then_some(activity),
                indexed_size: (size >= 0 && size != i64::MIN).then_some(size as u64),
            },
            next_query_frame_is_buffered(reader),
        )?;
    }
    Ok(())
}

struct SearchDatabase {
    root: PathBuf,
    root_key: String,
    terms: Vec<String>,
    conn: Connection,
}

impl SearchDatabase {
    fn open((root, terms): (PathBuf, Vec<String>)) -> Result<Self, String> {
        let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
        let root_key = normalize_index_dir(&root);
        Ok(Self {
            root,
            root_key,
            terms,
            conn: open_index_db_for_search()?,
        })
    }
}

fn immediate_timeout(opts: &Options) -> Option<SearchRun> {
    opts.timeout_dur
        .is_some_and(|timeout| timeout.is_zero())
        .then(|| SearchRun {
            lines: Vec::new(),
            timed_out: true,
            incomplete: false,
        })
}

// The caller checks live coverage immediately before attempting the socket.
fn run_indexed_via_daemon(
    opts: &Options,
    prepared: &SearchDatabase,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
) -> Result<Option<SearchRun>, String> {
    /* The daemon protocol predates case-sensitive requests. Use the local
     * indexed query path until that protocol grows a versioned flag. */
    if opts.case_sensitive {
        return Ok(None);
    }

    let socket =
        query_socket_path().ok_or_else(|| "Could not determine fsx cache dir".to_string())?;
    if !fs::symlink_metadata(&socket)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
    {
        return Ok(None);
    }
    let mut stream = match UnixStream::connect(&socket) {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(daemon_handshake_timeout(opts.timeout_dur)))
        .map_err(|e| e.to_string())?;
    if write_query_request(&mut stream, opts, &prepared.root, &prepared.terms).is_err() {
        return Ok(None);
    }
    let mut reader = match begin_query_results(stream)? {
        Some(reader) => reader,
        None => return Ok(None),
    };
    configure_daemon_result_timeout(&reader, opts.timeout_dur).map_err(|e| e.to_string())?;
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    if opts.recent_limit.is_none() && can_stream_direct(opts, use_style) {
        let stdout = io::stdout();
        let mut output = StreamingWriter::new(64 * 1024, stdout.lock());
        let mut cache_state = if opts.cache_output {
            init_raw_cache_state()
        } else {
            None
        };
        let mut emitted = 0usize;
        let result =
            read_query_results_with_readiness(&mut reader, |result, next_frame_buffered| {
                if opts.limit.is_some_and(|limit| emitted >= limit) {
                    return Err(QUERY_CONSUMER_STOP.to_string());
                }
                if let Some(state) = cache_state.as_mut() {
                    cache_raw_record_path(&result.path, result.is_dir, result.path_encoded, state);
                }
                if opts.index_binary {
                    write_binary_path_record(&mut output, &result.path, result.path_encoded)
                        .map_err(|e| e.to_string())?;
                } else {
                    let display_path = if opts.lossless_paths && !result.path_encoded {
                        fsx::encode_lossless_path(Path::new(&result.path))
                    } else {
                        result.path.clone()
                    };
                    output
                        .write_all(escape_terminal_text(&display_path).as_bytes())
                        .and_then(|_| output.write_all(b"\n"))
                        .map_err(|e| e.to_string())?;
                }
                emitted += 1;
                output.finish_row().map_err(|e| e.to_string())?;
                output.flush_if_due().map_err(|e| e.to_string())?;
                if !next_frame_buffered {
                    output.flush_pending().map_err(|e| e.to_string())?;
                }
                Ok(())
            });
        if let Err(error) = result {
            if error != QUERY_CONSUMER_STOP {
                return Err(format!("indexed query failed after output: {error}"));
            }
        }
        output.flush().map_err(|e| e.to_string())?;
        if let Some(state) = cache_state {
            let _ = state.cache.finish();
        }
        return Ok(Some(SearchRun {
            lines: Vec::new(),
            timed_out: false,
            incomplete: false,
        }));
    }
    if can_stream_rendered(opts) {
        let stdout = io::stdout();
        let mut output = StreamingWriter::new(64 * 1024, stdout.lock());
        let mut render_cache = RenderCache::default();
        let mut cache_state = opts.cache_output.then(init_raw_cache_state).flatten();
        let mut context = RenderContext {
            use_style,
            add_decorator: stdout_is_tty || opts.classify,
            colors,
            opts,
            highlight: None,
            cache: &mut render_cache,
        };
        let mut emitted = 0usize;
        let result = read_query_results_with_readiness(&mut reader, |row, next_frame_buffered| {
            if let Some(state) = cache_state.as_mut() {
                cache_raw_record_path(&row.path, row.is_dir, row.path_encoded, state);
            }
            if opts.limit.is_some_and(|limit| emitted >= limit) {
                return if opts.cache_output {
                    Ok(())
                } else {
                    Err(QUERY_CONSUMER_STOP.to_string())
                };
            }
            writeln!(output, "{}", render_styled_path(&row, &mut context))
                .map_err(|e| e.to_string())?;
            emitted += 1;
            output.finish_row().map_err(|e| e.to_string())?;
            output.flush_if_due().map_err(|e| e.to_string())?;
            if !next_frame_buffered {
                output.flush_pending().map_err(|e| e.to_string())?;
            }
            Ok(())
        });
        if let Err(error) = result {
            if error != QUERY_CONSUMER_STOP {
                return Err(format!("indexed query failed after output: {error}"));
            }
        }
        output.flush().map_err(|e| e.to_string())?;
        if let Some(state) = cache_state {
            let _ = state.cache.finish();
        }
        return Ok(Some(SearchRun {
            lines: Vec::new(),
            timed_out: false,
            incomplete: false,
        }));
    }
    let mut results = Vec::new();
    read_query_results(&mut reader, |result| {
        results.push(result);
        Ok(())
    })
    .map_err(|error| format!("indexed query failed: {error}"))?;
    if let Some(limit) = opts.recent_limit {
        let order = opts.sort_order.unwrap_or(SortOrder::Desc);
        results.sort_unstable_by(|a, b| {
            let a_activity = a.indexed_activity_nanos.unwrap_or(0);
            let b_activity = b.indexed_activity_nanos.unwrap_or(0);
            match order {
                SortOrder::Asc => a_activity
                    .cmp(&b_activity)
                    .then_with(|| a.is_dir.cmp(&b.is_dir))
                    .then_with(|| a.path.cmp(&b.path)),
                SortOrder::Desc => b_activity
                    .cmp(&a_activity)
                    .then_with(|| a.is_dir.cmp(&b.is_dir))
                    .then_with(|| a.path.cmp(&b.path)),
            }
        });
        results.truncate(limit);
    } else if preliminary_path_sort_needed(opts) {
        results.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(Some(SearchRun {
        lines: final_transform_with_dirsizes(
            results,
            opts,
            use_style,
            stdout_is_tty,
            colors,
            cache,
            None,
            |items, cache| {
                let _ = populate_indexed_dirsize_cache(
                    &prepared.conn,
                    &prepared.root_key,
                    items,
                    opts,
                    cache,
                );
            },
        ),
        timed_out: false,
        incomplete: false,
    }))
}

pub(crate) fn run_indexed(
    opts: &Options,
    content_spec: Option<&ContainsAllSpec>,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
    watched_only: bool,
) -> Result<Option<SearchRun>, String> {
    if let Some(expired) = immediate_timeout(opts) {
        return Ok(Some(expired));
    }
    let prepared = SearchDatabase::open(indexed_root_from_opts(opts, content_spec)?)?;
    let clean = watch_state_covers_root(&prepared.conn, &prepared.root_key)?;
    if clean {
        if let Some(result) = run_indexed_via_daemon(opts, &prepared, cache, colors)? {
            return Ok(Some(result));
        }
    }
    let clean = clean && watch_state_covers_root(&prepared.conn, &prepared.root_key)?;
    if watched_only && !clean {
        return Ok(None);
    }
    run_local_indexed(opts, prepared, clean, cache, colors).map(Some)
}

fn run_local_indexed(
    opts: &Options,
    prepared: SearchDatabase,
    clean_index: bool,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
) -> Result<SearchRun, String> {
    let SearchDatabase {
        root_key,
        terms,
        conn,
        ..
    } = prepared;
    let root_prefix = index_path_prefix(&root_key);
    let mut type_flag = if opts.force_dir {
        Some(TypeFlag::Dir)
    } else if opts.force_file {
        Some(TypeFlag::File)
    } else {
        None
    };
    let mut regexes = Vec::new();
    for term in &terms {
        let parsed = parse_name_pattern(term, opts.regex_mode);
        if parsed.type_flag == Some(TypeFlag::Dir) && !opts.force_file {
            type_flag = Some(TypeFlag::Dir);
        }
        regexes.push(
            RegexBuilder::new(&parsed.regex)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {}", e))?,
        );
    }
    let fts_ready = index_search_is_ready(&conn);
    let covering_root = covering_index_root(&conn, &root_key)?;
    let refresh_root = covering_root.as_deref().unwrap_or(&root_key);
    if !clean_index {
        spawn_index_refresh(refresh_root, opts, covering_root.is_none());
    }
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let base_name_expr = "lower(s.value)";
    let full_path_expr =
        "lower((CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END)";
    let sql_field_expr = if opts.force_full {
        full_path_expr
    } else {
        base_name_expr
    };
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let mut sql = String::from(
        "SELECT d.path, s.value, e.kind, e.mtime, e.size, e.activity
         FROM entries e
         JOIN dirs d ON e.dir_id = d.id
         JOIN strings s ON e.name_id = s.id
         WHERE (d.path = ? OR (d.path >= ? AND d.path < ?))",
    );
    let mut sql_params = vec![root_key.clone(), root_prefix.clone(), root_prefix_end];
    match type_flag {
        Some(TypeFlag::Dir) => sql.push_str(" AND e.kind = 1"),
        Some(TypeFlag::File) => sql.push_str(" AND e.kind != 1"),
        None => {}
    }
    for term in &terms {
        if let Some((condition, extra_params)) = sql_prefilter_for_term(
            term,
            opts.regex_mode,
            opts.case_sensitive,
            opts.force_full,
            sql_field_expr,
            fts_ready,
        ) {
            sql.push_str(" AND ");
            sql.push('(');
            sql.push_str(&condition);
            sql.push(')');
            sql_params.extend(extra_params);
        }
    }
    let render_stream = can_stream_rendered(opts) && !can_stream_direct(opts, use_style);
    if render_stream {
        // Buffered styled output was lexically sorted by the complete path.
        // Preserve that ordering while letting SQLite spill sorting to disk.
        sql.push_str(" ORDER BY (CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END COLLATE BINARY");
    }
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params_from_iter(sql_params.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    if can_stream_direct(opts, use_style) || render_stream {
        let stdout = io::stdout();
        let mut lock = StreamingWriter::new(64 * 1024, stdout.lock());
        let mut render_cache = RenderCache::default();
        let mut context = RenderContext {
            use_style,
            add_decorator: stdout_is_tty || opts.classify,
            colors,
            opts,
            highlight: None,
            cache: &mut render_cache,
        };
        let mut cache_state = if opts.cache_output {
            init_raw_cache_state()
        } else {
            None
        };
        let mut emitted = 0usize;

        for row in rows {
            // Rejected SQL candidates still count as scan activity: do not
            // strand a previously accepted row while many candidates fail the
            // final regex, visibility, or path filters.
            lock.flush_if_due().map_err(|e| e.to_string())?;
            let (dir_path, name, kind, _mtime, _size, _activity) =
                row.map_err(|e| e.to_string())?;
            let is_dir = kind == 1;
            if matches!(type_flag, Some(TypeFlag::Dir)) && !is_dir {
                continue;
            }
            if matches!(type_flag, Some(TypeFlag::File)) && is_dir {
                continue;
            }
            let mut path = if dir_path == "/" {
                format!("/{}", name)
            } else {
                format!("{}/{}", dir_path, name)
            };
            if is_dir {
                path.push('/');
            }
            if is_root_index_excluded_path(&root_key, &path) {
                continue;
            }
            if opts.visible_only && path_has_hidden_component_below(&path, &root_key) {
                continue;
            }
            let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            let matched = if opts.force_full {
                regexes.iter().all(|re| re.is_match(&path))
            } else {
                regexes.iter().all(|re| re.is_match(base))
            };
            if !matched {
                continue;
            }
            if opts.force_full && regexes.len() > 1 && !regexes.iter().any(|re| re.is_match(base)) {
                continue;
            }
            let limited = opts.limit.is_some_and(|limit| emitted >= limit);
            if limited && !(render_stream && opts.cache_output) {
                break;
            }
            if let Some(state) = cache_state.as_mut() {
                cache_raw_record_path(&path, is_dir, true, state);
            }
            if limited {
                continue;
            }
            if render_stream {
                let row = SearchResult {
                    path,
                    path_encoded: true,
                    is_dir,
                    is_symlink: kind == 2,
                    metadata: None,
                    indexed_size: None,
                    indexed_activity_nanos: None,
                };
                writeln!(lock, "{}", render_styled_path(&row, &mut context))
                    .map_err(|e| e.to_string())?;
            } else if opts.index_binary {
                write_binary_path_record(&mut lock, &path, true).map_err(|e| e.to_string())?;
            } else {
                let display_path = escape_terminal_text(&path);
                lock.write_all(display_path.as_bytes())
                    .and_then(|_| lock.write_all(b"\n"))
                    .map_err(|e| e.to_string())?;
            }
            emitted += 1;
            lock.finish_row().map_err(|e| e.to_string())?;
        }
        lock.flush().map_err(|e| e.to_string())?;
        if let Some(state) = cache_state {
            let _ = state.cache.finish();
        }
        return Ok(SearchRun {
            lines: Vec::new(),
            timed_out: false,
            incomplete: false,
        });
    }

    let mut results = Vec::new();
    for row in rows {
        let (dir_path, name, kind, mtime, size, activity) = row.map_err(|e| e.to_string())?;
        let is_dir = kind == 1;
        let is_symlink = kind == 2;
        if matches!(type_flag, Some(TypeFlag::Dir)) && !is_dir {
            continue;
        }
        if matches!(type_flag, Some(TypeFlag::File)) && is_dir {
            continue;
        }
        let mut path = if dir_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", dir_path, name)
        };
        if is_dir {
            path.push('/');
        }
        if is_root_index_excluded_path(&root_key, &path) {
            continue;
        }
        if opts.visible_only && path_has_hidden_component_below(&path, &root_key) {
            continue;
        }
        let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let matched = if opts.force_full {
            regexes.iter().all(|re| re.is_match(&path))
        } else {
            regexes.iter().all(|re| re.is_match(base))
        };
        if !matched {
            continue;
        }
        if opts.force_full && regexes.len() > 1 && !regexes.iter().any(|re| re.is_match(base)) {
            continue;
        }
        results.push(SearchResult {
            path,
            path_encoded: true,
            is_dir,
            is_symlink,
            metadata: None,
            indexed_activity_nanos: activity.or(mtime),
            indexed_size: size.and_then(|value| u64::try_from(value).ok()),
        });
    }
    if preliminary_path_sort_needed(opts) {
        results.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(SearchRun {
        lines: final_transform_with_dirsizes(
            results,
            opts,
            use_style,
            stdout_is_tty,
            colors,
            cache,
            None,
            |items, cache| {
                if clean_index {
                    let _ = populate_indexed_dirsize_cache(&conn, &root_key, items, opts, cache);
                }
            },
        ),
        timed_out: false,
        incomplete: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_recent_plan_keeps_equal_time_cutoff_and_caps_both_probes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dirs(id INTEGER PRIMARY KEY,path TEXT UNIQUE);
             CREATE TABLE strings(id INTEGER PRIMARY KEY,value TEXT UNIQUE);
             CREATE TABLE entries(id INTEGER PRIMARY KEY,dir_id INTEGER,name_id INTEGER,kind INTEGER,activity INTEGER,size INTEGER);
             CREATE INDEX idx_entries_kind_activity ON entries(kind,activity DESC);
             CREATE INDEX idx_entries_dir ON entries(dir_id);
             CREATE INDEX idx_entries_dir_kind_activity ON entries(dir_id,kind,activity DESC);
             INSERT INTO dirs VALUES(1,'/base'),(2,'/base/sub'),(3,'/baseX');
             INSERT INTO strings VALUES(1,'first'),(2,'second'),(3,'third'),(4,'outside');
             INSERT INTO entries VALUES (1,2,1,0,9,0),(2,1,2,0,9,0),(3,2,3,0,9,0),(4,3,4,0,12,0);"
        ).unwrap();
        assert!(prefer_local_recent_plan(&conn, "/base", "/base/", "/base0").unwrap());
        assert!(!prefer_local_recent_plan(&conn, "/", "/", "0").unwrap());
        for local in [true, false] {
            for (order, expected) in [(SortOrder::Desc, "first"), (SortOrder::Asc, "third")] {
                let sql = recent_query_base(local) + recent_order_sql(order) + " LIMIT 1";
                let name: String = conn
                    .query_row(&sql, params![0, "/base", "/base/", "/base0"], |r| r.get(1))
                    .unwrap();
                assert_eq!(name, expected);
            }
        }
        conn.execute_batch(
            "WITH RECURSIVE x(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM x WHERE n<32)
                    INSERT INTO dirs(path) SELECT '/base/empty' || n FROM x;",
        )
        .unwrap();
        assert!(!prefer_local_recent_plan(&conn, "/base", "/base/", "/base0").unwrap());
        conn.execute_batch(
            "DELETE FROM dirs WHERE path LIKE '/base/empty%';
            WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<509)
                    INSERT INTO entries(dir_id,kind,activity,name_id) SELECT 1,0,n,1 FROM x;",
        )
        .unwrap();
        assert!(!prefer_local_recent_plan(&conn, "/base", "/base/", "/base0").unwrap());
    }

    fn result_frame(path: &[u8]) -> Vec<u8> {
        // Independent protocol fixture: flags, activity, size, then path bytes.
        let mut frame = Vec::new();
        frame.extend_from_slice(&(17u32 + path.len() as u32).to_le_bytes());
        frame.push(0);
        frame.extend_from_slice(&i64::MIN.to_le_bytes());
        frame.extend_from_slice(&4i64.to_le_bytes());
        frame.extend_from_slice(path);
        frame
    }

    #[test]
    fn buffered_daemon_burst_does_not_request_a_flush_per_result() {
        let (reader, mut peer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut bytes = Vec::new();
        for number in 0..32 {
            bytes.extend_from_slice(&result_frame(format!("/r/{number}").as_bytes()));
        }
        bytes.extend_from_slice(&0u32.to_le_bytes());
        peer.write_all(&bytes).unwrap();
        let mut reader = BufReader::new(reader);
        let mut paths = Vec::new();
        read_query_results_with_readiness(&mut reader, |row, next_frame_buffered| {
            assert!(next_frame_buffered, "complete burst is already buffered");
            paths.push(row.path);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            paths,
            (0..32)
                .map(|number| format!("/r/{number}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn daemon_readiness_publishes_rows_before_partial_next_headers_and_bodies() {
        for split in [2, 4, 12] {
            let first = result_frame(b"/r/first");
            let second = result_frame(b"/r/second");
            let third = result_frame(b"/r/third");
            let (reader, mut peer) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            // The first record is complete, but the next length/body is not.
            let mut initial = first;
            initial.extend_from_slice(&second[..split]);
            peer.write_all(&initial).unwrap();
            let (sent, received) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut reader = BufReader::new(reader);
                read_query_results_with_readiness(&mut reader, |row, next_frame_buffered| {
                    sent.send((row.path, next_frame_buffered)).unwrap();
                    Ok(())
                })
            });
            assert_eq!(
                received.recv_timeout(Duration::from_secs(2)).unwrap(),
                ("/r/first".to_owned(), false),
                "first output must be publishable before reading the incomplete next frame"
            );
            let mut middle = second[split..].to_vec();
            middle.extend_from_slice(&third[..split]);
            peer.write_all(&middle).unwrap();
            assert_eq!(
                received.recv_timeout(Duration::from_secs(2)).unwrap(),
                ("/r/second".to_owned(), false),
                "later sparse output must be publishable too"
            );
            let mut final_bytes = third[split..].to_vec();
            final_bytes.extend_from_slice(&0u32.to_le_bytes());
            peer.write_all(&final_bytes).unwrap();
            assert_eq!(
                received.recv_timeout(Duration::from_secs(2)).unwrap().0,
                "/r/third"
            );
            worker.join().unwrap().unwrap();
        }
    }

    #[test]
    fn daemon_readiness_keeps_frame_validation_and_early_consumer_stop() {
        for bytes in [
            16u32.to_le_bytes().to_vec(),
            (QUERY_MAX_FRAME as u32 + 1).to_le_bytes().to_vec(),
            vec![17, 0, 0, 0, 0, 0],
            result_frame(b"/r/invalid-\xff"),
        ] {
            let (reader, mut peer) = UnixStream::pair().unwrap();
            peer.write_all(&bytes).unwrap();
            drop(peer);
            let mut reader = BufReader::new(reader);
            let mut emitted = false;
            assert!(read_query_results_with_readiness(&mut reader, |_, _| {
                emitted = true;
                Ok(())
            })
            .is_err());
            assert!(!emitted);
        }

        let (reader, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(&result_frame(b"/r/first")).unwrap();
        let mut reader = BufReader::new(reader);
        let result = read_query_results_with_readiness(&mut reader, |_, _| {
            Err(QUERY_CONSUMER_STOP.to_owned())
        });
        assert_eq!(result.unwrap_err(), QUERY_CONSUMER_STOP);
    }

    #[test]
    fn daemon_handshake_is_bounded_but_unlimited_results_have_no_read_timeout() {
        assert_eq!(daemon_handshake_timeout(None), Duration::from_secs(6));
        assert_eq!(
            daemon_handshake_timeout(Some(Duration::from_secs(60))),
            Duration::from_secs(60)
        );
        assert_eq!(
            daemon_handshake_timeout(Some(Duration::from_millis(25))),
            Duration::from_millis(25)
        );
        assert_eq!(
            daemon_handshake_timeout(Some(Duration::ZERO)),
            Duration::from_secs(6)
        );
        let (stream, _peer) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(daemon_handshake_timeout(None)))
            .unwrap();
        assert_eq!(stream.read_timeout().unwrap(), Some(Duration::from_secs(6)));
        let reader = BufReader::new(stream);
        configure_daemon_result_timeout(&reader, None).unwrap();
        assert_eq!(reader.get_ref().read_timeout().unwrap(), None);
        configure_daemon_result_timeout(&reader, Some(Duration::from_secs(60))).unwrap();
        assert_eq!(
            reader.get_ref().read_timeout().unwrap(),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn zero_search_deadline_bypasses_daemon_before_accessing_index_state() {
        let opts = super::super::super::cli::parse_args_from(
            ["--timeout", "0", "needle"].into_iter().map(str::to_owned),
        )
        .unwrap();
        let mut cache = DirStatsCache::default();
        let colors = fsx::colors::parse_ls_colors_value("");
        let result = run_indexed(&opts, None, &mut cache, &colors, false)
            .unwrap()
            .expect("zero timeout must not fall back to an unlimited indexed query");
        assert!(result.timed_out);
        assert!(!result.incomplete);
        assert!(result.lines.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn binary_index_record_restores_non_utf8_path_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let raw = PathBuf::from(OsString::from_vec(b"/tmp/invalid-\xff".to_vec()));
        let encoded = fsx::encode_lossless_path(&raw);
        let mut output = Vec::new();
        write_binary_path_record(&mut output, &encoded, true).expect("write record");

        let length = u32::from_le_bytes(output[..4].try_into().expect("length")) as usize;
        assert_eq!(length, raw.as_os_str().as_bytes().len());
        assert_eq!(&output[4..], raw.as_os_str().as_bytes());
    }
}
