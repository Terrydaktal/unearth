use super::*;

pub(super) fn matches_terms(
    opts: &Options,
    terms: &[String],
    regexes: &[regex::Regex],
    path: &str,
) -> bool {
    let text = path_text(path, true, false);
    let full = text.trim_end_matches('/');
    let base = full.rsplit('/').next().unwrap_or("");
    if opts.force_full && opts.contains_all && opts.recent_limit.is_none() {
        return regexes.iter().all(|re| re.is_match(&text))
            && (regexes.len() == 1 || regexes.iter().any(|re| re.is_match(base)));
    }
    terms.iter().zip(regexes).all(|(term, re)| {
        if opts.force_full && opts.recent_limit.is_some() {
            re.is_match(full)
        } else {
            re.is_match(base)
                || (opts.force_full
                    && pattern_prefers_full_path(term, opts.regex_mode)
                    && re.is_match(full))
        }
    })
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

pub(super) struct Selection {
    pub(super) sql: String,
    pub(super) sql_params: Vec<String>,
    pub(super) regexes: Vec<regex::Regex>,
}

pub(super) fn selection(
    conn: &Connection,
    root_key: &str,
    terms: &[String],
    opts: &Options,
) -> Result<Selection, String> {
    let root_prefix = index_path_prefix(root_key);
    let mut type_flag = if opts.force_dir {
        Some(TypeFlag::Dir)
    } else if opts.force_file {
        Some(TypeFlag::File)
    } else {
        None
    };
    let mut regexes = Vec::new();
    for term in terms {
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
    let full_path_expr = "lower((CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END)";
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
    let mut sql_params = vec![root_key.to_owned(), root_prefix, root_prefix_end];
    match type_flag {
        Some(TypeFlag::Dir) => sql.push_str(" AND e.kind = 1"),
        Some(TypeFlag::File) => sql.push_str(" AND e.kind != 1"),
        None => {}
    }
    for term in terms {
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
    Ok(Selection {
        sql,
        sql_params,
        regexes,
    })
}

// Borrow SQLite text; only materialize one path, not separate owned parent
// and filename strings as well. WHERE already checks the requested kind.
pub(super) fn selected_row(
    row: &rusqlite::Row<'_>,
    opts: &Options,
    root: &str,
    terms: &[String],
    regexes: &[regex::Regex],
) -> rusqlite::Result<Option<SearchResult>> {
    let dir_path = row
        .get_ref(0)?
        .as_str()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let name = row
        .get_ref(1)?
        .as_str()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    // Most searches only inspect the basename. Reject non-matching names
    // before allocating a complete path, especially for non-FTS patterns.
    if !opts.force_full {
        let text = path_text(name, true, false);
        if !regexes.iter().all(|re| re.is_match(&text)) {
            return Ok(None);
        }
    }
    let kind = row.get::<_, i64>(2)?;
    let mut path = String::with_capacity(dir_path.len() + name.len() + 2);
    path.push_str(dir_path);
    if dir_path != "/" {
        path.push('/');
    }
    path.push_str(name);
    if kind == 1 {
        path.push('/');
    }
    if is_root_index_excluded_path(root, &path)
        || (opts.visible_only && path_has_hidden_component_below(&path, root))
        || (opts.force_full && !matches_terms(opts, terms, regexes, &path))
    {
        return Ok(None);
    }
    Ok(Some(SearchResult {
        path,
        path_encoded: true,
        is_dir: kind == 1,
        is_symlink: kind == 2,
        metadata: None,
        indexed_activity_nanos: row.get::<_, Option<i64>>(5)?.or(row.get(3)?),
        indexed_size: row
            .get::<_, Option<i64>>(4)?
            .and_then(|n| u64::try_from(n).ok()),
    }))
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
    let Selection {
        sql,
        sql_params,
        regexes,
    } = selection(conn, &root_key, &terms, opts)?;
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params_from_iter(sql_params.iter()), |row| {
            selected_row(row, opts, &root_key, &terms, &regexes)
        })
        .map_err(|e| e.to_string())?;
    let mut emitted = 0;
    for row in rows {
        let Some(row) = row.map_err(|e| e.to_string())? else {
            continue;
        };
        emit(row)?;
        emitted += 1;
        if opts.limit.is_some_and(|limit| emitted >= limit) {
            break;
        }
    }
    Ok(())
}
