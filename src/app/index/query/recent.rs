use super::*;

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
pub(super) fn prefer_local_recent_plan(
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

pub(super) fn recent_query_base(local: bool) -> String {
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
pub(super) fn recent_order_sql(order: SortOrder) -> &'static str {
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
    let before = watch_coverage(&prepared.conn, &prepared.root_key, opts);
    if before.is_some() {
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
    let covering_root = covering_index_root(&conn, &root_key)?;
    let refresh_root = covering_root.as_deref().unwrap_or(&root_key).to_string();
    // A failed socket attempt can span a watcher transition.
    let live = before.is_some() && before == watch_coverage(&conn, &root_key, opts);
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
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let order = opts.sort_order.unwrap_or(SortOrder::Desc);
    // Do not allocate the user-supplied limit up front (it may be usize::MAX).
    let mut results = Vec::with_capacity(limit.min(1024));
    visit_recent(opts, &conn, &root_key, &terms, limit, |item| {
        results.push(item);
        Ok(())
    })?;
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
            crate::app::presentation::OutputMode {
                use_style,
                stdout_is_tty,
            },
            colors,
            cache,
            None,
            |items, cache| {
                if live {
                    let _ = populate_indexed_dirsize_cache(&conn, &root_key, items, opts, cache);
                }
            },
        )?,
        timed_out: false,
        incomplete: false,
    })
}

#[cfg(feature = "watcher")]
pub(crate) fn query_recent_rows<F>(opts: &Options, conn: &Connection, emit: F) -> Result<(), String>
where
    F: FnMut(SearchResult) -> Result<(), String>,
{
    let limit = opts
        .recent_limit
        .ok_or_else(|| "--recent requires a positive integer".to_string())?;
    let (root_raw, terms) = recent_query_from_opts(opts)?;
    let root = fs::canonicalize(&root_raw).map_err(|e| e.to_string())?;
    let root_key = normalize_index_dir(&root);
    visit_recent(opts, conn, &root_key, &terms, limit, emit)
}

/// One SQL planner, prefilter and record decoder for local and socket reads.
fn visit_recent(
    opts: &Options,
    conn: &Connection,
    root_key: &str,
    terms: &[String],
    limit: usize,
    mut emit: impl FnMut(SearchResult) -> Result<(), String>,
) -> Result<(), String> {
    let root_prefix = index_path_prefix(root_key);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let fts_ready = index_search_is_ready(conn);
    let mut regexes = Vec::with_capacity(terms.len());
    for term in terms {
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
    let full_path_expr = "lower((CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END)";
    let sql_field_expr = if opts.force_full {
        full_path_expr
    } else {
        base_name_expr
    };
    let mut sql = recent_query_base(prefer_local_recent_plan(
        conn,
        root_key,
        &root_prefix,
        &root_prefix_end,
    )?);
    let mut term_params = Vec::<String>::new();
    for term in terms {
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
            query_params.push(root_key.to_owned().into());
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
                if is_root_index_excluded_path(root_key, &path) {
                    continue;
                }
                if opts.visible_only && path_has_hidden_component_below(&path, root_key) {
                    continue;
                }
                if !matches_terms(opts, terms, &regexes, &path) {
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
