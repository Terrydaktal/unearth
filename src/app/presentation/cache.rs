use super::*;

fn raw_error(e: std::io::Error) -> String {
    format!("unearth: cannot publish raw path cache: {e}")
}

pub(crate) fn init_raw_cache_state(opts: &Options) -> Result<Option<RawCacheState>, String> {
    if !opts.cache_output {
        return Ok(None);
    }
    // A single tree traversal, or an indexed query, emits each pathname once.
    // Multiple search-directory matches, however, can contain one another.
    let overlapping = !opts.force_full
        && opts.positional.get(1).is_some_and(|root| {
            matches!(
                crate::app::patterns::parse_search_dir(
                    root,
                    opts.regex_mode,
                    opts.force_pattern_mode
                ),
                crate::app::model::SearchDirMode::Pattern(_)
            )
        });
    Ok(Some(RawCacheState {
        cache: fsx::path_cache::RawPathCache::open().map_err(raw_error)?,
        seen_dirs: HashSet::new(),
        seen_files: overlapping.then(HashSet::new),
    }))
}

pub(crate) fn cache_raw_record_path(
    path: &str,
    is_dir: bool,
    encoded: bool,
    state: &mut RawCacheState,
) -> Result<(), String> {
    let mut dir = |p: &str| -> Result<(), String> {
        if !state.seen_dirs.contains(p) {
            state
                .cache
                .write_dir(&result_path(p, encoded))
                .map_err(raw_error)?;
            state.seen_dirs.insert(p.into());
        }
        Ok(())
    };
    if is_dir {
        if path.ends_with('/') {
            dir(path)?;
        } else {
            dir(&format!("{path}/"))?;
        }
    }
    let trimmed = path.trim_end_matches('/');
    dir(trimmed.rfind('/').map(|i| &trimmed[..=i]).unwrap_or("./"))?;
    if !is_dir
        && state
            .seen_files
            .as_mut()
            .is_none_or(|seen| seen.insert(path.into()))
    {
        state
            .cache
            .write_file(&result_path(path, encoded))
            .map_err(raw_error)?;
    }
    Ok(())
}

pub(crate) fn cache_transform(items: &[SearchResult], opts: &Options) -> Result<(), String> {
    let Some(mut state) = init_raw_cache_state(opts)? else {
        return Ok(());
    };
    for item in items {
        cache_raw_record_path(&item.path, item.is_dir, item.path_encoded, &mut state)?;
    }
    state.cache.finish().map_err(raw_error)
}
