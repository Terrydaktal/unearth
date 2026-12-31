use super::*;

pub(crate) fn format_size_iec(bytes: u64) -> String {
    fsx::format_size_iec(bytes)
}

pub(crate) fn format_size_compact_3(bytes: u64) -> String {
    fsx::format_size_compact_3(bytes)
}

pub(crate) fn should_use_recursive_dirsize(item: &SearchResult, opts: &Options) -> bool {
    if !item.is_dir || item.is_symlink {
        return false;
    }
    opts.sizes || opts.long_extended || !opts.no_recurse
}

pub(crate) fn size_bytes_for_result(
    item: &SearchResult,
    opts: &Options,
    cache: &mut DirStatsCache,
) -> u64 {
    if should_use_recursive_dirsize(item, opts) {
        if should_skip_root_size_tree(&item.path) {
            return 0;
        }
        return get_dirsize_bytes(&item.path, item.path_encoded, cache).unwrap_or(0);
    }
    item.metadata
        .as_ref()
        .map(|m| m.len())
        .or(item.indexed_size)
        .unwrap_or(0)
}

pub(crate) fn result_activity_nanos(item: &SearchResult) -> Option<i64> {
    item.indexed_activity_nanos.or_else(|| {
        item.metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(system_time_to_unix_nanos)
    })
}

pub(crate) fn precompute_dirsize_cache(
    items: &[SearchResult],
    opts: &Options,
    cache: &mut DirStatsCache,
) {
    let need_recursive = opts.sizes
        || opts.long_extended
        || matches!(opts.sort_field, Some(SortField::Size) if !opts.no_recurse);
    if !need_recursive {
        return;
    }
    let mut needed_dirs: Vec<(String, bool)> = items
        .iter()
        .filter(|item| should_use_recursive_dirsize(item, opts))
        .map(|item| (normalize_dir_key(&item.path), item.path_encoded))
        .collect();
    needed_dirs.sort_by(|a, b| a.0.cmp(&b.0));
    needed_dirs.dedup_by(|a, b| a.0 == b.0);
    let mut keys = HashMap::<PathBuf, Vec<String>>::new();
    for (dir, encoded) in needed_dirs {
        if should_skip_root_size_tree(&dir)
            || cache.map.contains_key(&dir)
            || !opts.long_extended && cache.bytes_map.contains_key(&dir)
        {
            continue;
        }
        let path = fsx::path::full_path(&result_path(&dir, encoded));
        keys.entry(path).or_default().push(dir);
    }
    if keys.is_empty() {
        return;
    }
    let threads = crate::app::filesystem::effective_threads_override(opts, None);
    let computed = crate::app::aggregate::live_directory_stats(
        keys.keys().cloned().collect(),
        threads,
        &mut cache.incomplete,
    );
    for (path, (bytes, files)) in computed {
        for key in keys.remove(&path).unwrap_or_default() {
            cache.bytes_map.insert(key.clone(), bytes);
            cache.map.insert(
                key,
                DirStats {
                    bytes,
                    files,
                    human: format_size_iec(bytes),
                },
            );
        }
    }
}

pub(crate) fn sort_results(
    mut items: Vec<SearchResult>,
    opts: &Options,
    cache: &mut DirStatsCache,
) -> Vec<SearchResult> {
    let Some(field) = opts.sort_field else {
        if let Some(limit) = opts.limit {
            items.truncate(limit);
        }
        return items;
    };
    let order = opts.sort_order.unwrap_or(SortOrder::Asc);
    if field == SortField::Name {
        let mut keyed = items
            .into_iter()
            .map(|item| (item.path.to_lowercase(), item))
            .collect::<Vec<_>>();
        let compare = |a: &(String, SearchResult), b: &(String, SearchResult)| {
            let ordered = match order {
                SortOrder::Asc => a.0.cmp(&b.0),
                SortOrder::Desc => b.0.cmp(&a.0),
            };
            ordered.then_with(|| a.1.path.cmp(&b.1.path))
        };
        if let Some(limit) = opts.limit {
            if limit < keyed.len() {
                keyed.select_nth_unstable_by(limit, &compare);
                keyed.truncate(limit);
            }
        }
        keyed.sort_by(compare);
        return keyed.into_iter().map(|(_, item)| item).collect();
    }
    let mut keyed: Vec<_> = items
        .into_iter()
        .map(|item| {
            let key = match field {
                SortField::Date => i128::from(result_activity_nanos(&item).unwrap_or(0)),
                SortField::Size => i128::from(size_bytes_for_result(&item, opts, cache)),
                SortField::Name => unreachable!("name sorting is handled above"),
            };
            (key, item)
        })
        .collect();
    let compare = |a: &(i128, SearchResult), b: &(i128, SearchResult)| {
        let ord = a.0.cmp(&b.0);
        let ordered = match order {
            SortOrder::Asc => ord,
            SortOrder::Desc => ord.reverse(),
        };
        ordered.then_with(|| a.1.path.cmp(&b.1.path))
    };
    if let Some(limit) = opts.limit {
        if limit < keyed.len() {
            keyed.select_nth_unstable_by(limit, compare);
            keyed.truncate(limit);
        }
    }
    keyed.sort_by(compare);
    keyed.into_iter().map(|(_, item)| item).collect()
}

pub(crate) fn preliminary_path_sort_needed(opts: &Options) -> bool {
    // Raw-cache publication precedes the final sort, and counts use their own
    // ordering. Preserve those contracts; explicit result sorts own all others.
    opts.sort_field.is_none() || opts.cache_output || opts.counts
}

pub(crate) fn get_dirsize_stats(
    path: &str,
    encoded: bool,
    cache: &mut DirStatsCache,
) -> Option<DirStats> {
    let key = normalize_dir_key(path);
    if let Some(v) = cache.map.get(&key) {
        return Some(v.clone());
    }
    let walk_path = result_path(&key, encoded);
    let (_, (bytes, files)) =
        crate::app::aggregate::live_directory_stats(vec![walk_path], 1, &mut cache.incomplete)
            .pop()?;
    let stats = DirStats {
        files,
        bytes,
        human: format_size_iec(bytes),
    };
    cache.bytes_map.insert(key.clone(), bytes);
    cache.map.insert(key, stats.clone());
    Some(stats)
}

pub(crate) fn get_dirsize_bytes(
    path: &str,
    encoded: bool,
    cache: &mut DirStatsCache,
) -> Option<u64> {
    let key = normalize_dir_key(path);
    if let Some(v) = cache.bytes_map.get(&key) {
        return Some(*v);
    }
    if let Some(v) = cache.map.get(&key) {
        cache.bytes_map.insert(key.clone(), v.bytes);
        return Some(v.bytes);
    }
    get_dirsize_stats(path, encoded, cache).map(|stats| stats.bytes)
}
