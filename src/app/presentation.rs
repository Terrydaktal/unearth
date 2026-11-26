use super::filesystem::{get_dir_stats_native, normalize_dir_key, should_skip_root_size_tree};
use super::model::{
    system_time_to_unix_nanos, ColorSpec, DirStats, DirStatsCache, HighlightSpec, Options,
    RawCacheState, SearchResult, SortField, SortOrder,
};
use chrono::{Datelike, Local};
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

fn result_path(path: &str, encoded: bool) -> PathBuf {
    if encoded {
        fsx::decode_lossless_path(path)
    } else {
        PathBuf::from(path)
    }
}

pub(crate) fn style_enabled(opts: &Options, stdout_is_tty: bool) -> bool {
    match opts.color_when {
        super::model::ColorWhen::Auto => stdout_is_tty,
        super::model::ColorWhen::Always => true,
        super::model::ColorWhen::Never => false,
    }
}

pub(crate) fn escape_terminal_text(text: &str) -> Cow<'_, str> {
    fsx::terminal::escape_terminal_text(text)
}

pub(crate) fn can_stream_direct(opts: &Options, use_style: bool) -> bool {
    !use_style
        && !opts.classify
        && !opts.force_full
        && !opts.highlight_match
        && !opts.counts
        && opts.sort_field.is_none()
        && !opts.long_format
        && !opts.sizes
        && !opts.reverse
        && !opts.snapshot_cache
        && !opts.snapshot_refresh
        && !opts.absolute_paths
        && !opts.lossless_paths
        && !opts.hyperlinks
}

/// These rows have no whole-result ordering/width dependency. The renderer is
/// bounded; explicit raw-cache mode still retains its existing deduplication
/// sets and must consume all matches even when the display is limited.
pub(crate) fn can_stream_rendered(opts: &Options) -> bool {
    !opts.counts
        && opts.sort_field.is_none()
        && !opts.long_format
        && !opts.sizes
        && !opts.reverse
        && !opts.snapshot_cache
        && !opts.snapshot_refresh
        && !opts.absolute_paths
        && !opts.index_binary
        && opts.recent_limit.is_none()
}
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
    if !keys.is_empty() {
        super::filesystem::initialize_search_workers(opts, None);
    }
    let computed = super::aggregate::live_directory_stats(keys.keys().cloned().collect());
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

pub(crate) fn absolute_paths_transform(
    mut items: Vec<SearchResult>,
    opts: &Options,
) -> Vec<SearchResult> {
    if !opts.absolute_paths {
        return items;
    }
    let cwd_abs = env::current_dir()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok())
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let cwd_abs_str = cwd_abs.to_string_lossy().to_string();
    for item in items.iter_mut() {
        if !item.path.starts_with('/') {
            item.path = format!("{}/{}", cwd_abs_str, item.path.trim_start_matches("./"));
        }
    }
    items
}

pub(crate) fn init_raw_cache_state() -> Option<RawCacheState> {
    let cache = fsx::path_cache::RawPathCache::open().ok()?;
    Some(RawCacheState {
        cache,
        seen_dirs: HashSet::new(),
        seen_files: HashSet::new(),
    })
}

pub(crate) fn cache_raw_record_path(
    path: &str,
    is_dir: bool,
    encoded: bool,
    state: &mut RawCacheState,
) {
    if is_dir {
        let mut p = path.to_string();
        if !p.ends_with('/') {
            p.push('/');
        }
        if state.seen_dirs.insert(p.clone()) {
            let _ = state.cache.write_dir(&result_path(&p, encoded));
        }
    } else if state.seen_files.insert(path.to_string()) {
        let _ = state.cache.write_file(&result_path(path, encoded));
    }
    let mut parent = path.trim_end_matches('/').to_string();
    if let Some(idx) = parent.rfind('/') {
        parent = parent[..idx].to_string();
        if parent.is_empty() {
            parent = "/".to_string();
        } else if !parent.ends_with('/') {
            parent.push('/');
        }
    } else {
        parent = "./".to_string();
    }
    if state.seen_dirs.insert(parent.clone()) {
        let _ = state.cache.write_dir(&result_path(&parent, encoded));
    }
}

pub(crate) fn cache_transform(items: &Vec<SearchResult>, opts: &Options) {
    if !opts.cache_output {
        return;
    }
    let Some(mut state) = init_raw_cache_state() else {
        return;
    };
    for item in items {
        cache_raw_record_path(&item.path, item.is_dir, item.path_encoded, &mut state);
    }
    let _ = state.cache.finish();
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
    let (bytes, files) = get_dir_stats_native(&walk_path, true);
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
    let (bytes, _) = get_dir_stats_native(&result_path(&key, encoded), false);
    cache.bytes_map.insert(key, bytes);
    Some(bytes)
}

pub(crate) fn add_info_transform(
    items: Vec<SearchResult>,
    cache: &mut DirStatsCache,
    context: &mut RenderContext<'_>,
) -> Vec<String> {
    if !context.opts.long_format {
        return items.into_iter().map(|i| i.path).collect();
    }
    let mut rows = Vec::with_capacity(items.len());
    let mut max_size_width = 0usize;
    let now = Local::now();
    let now_year = now.year();
    let now_timestamp = now.timestamp();
    for item in items {
        let dt_str = result_activity_nanos(&item)
            .map(|activity_nanos| {
                fsx::format_time_display(
                    activity_nanos.div_euclid(1_000_000_000),
                    now_year,
                    now_timestamp,
                )
            })
            .unwrap_or_else(|| "-".to_string());
        let mut human_size = format_size_iec(
            item.metadata
                .as_ref()
                .map(|metadata| metadata.len())
                .or(item.indexed_size)
                .unwrap_or(0),
        );
        let mut extra = String::new();
        if context.opts.long_extended {
            if item.is_symlink {
                let link_path = item.path.trim_end_matches('/');
                if fs::metadata(result_path(link_path, item.path_encoded))
                    .map(|m| m.is_dir())
                    .unwrap_or(false)
                {
                    extra = " 0".to_string();
                }
            } else if item.is_dir {
                if let Some(stats) = get_dirsize_stats(&item.path, item.path_encoded, cache) {
                    human_size = stats.human;
                    extra = format!(" {}", stats.files);
                }
            }
        }
        let path_display = render_styled_path(&item, context);
        max_size_width = max_size_width.max(human_size.len());
        rows.push((Some((dt_str, human_size, extra)), path_display));
    }
    let mut out = Vec::with_capacity(rows.len());
    for (info, path_display) in rows {
        if let Some((dt_str, human_size, extra)) = info {
            let padded_size = format!("{:>width$}", human_size, width = max_size_width);
            let size_display = style_size(&padded_size, context.use_style);
            let date_display = fsx::terminal::dim_text(&dt_str, context.use_style);
            out.push(format!(
                "{} {}{} {}",
                date_display, size_display, extra, path_display
            ));
        }
    }
    out
}

pub(crate) fn sizes_transform(
    items: Vec<SearchResult>,
    cache: &mut DirStatsCache,
    context: &mut RenderContext<'_>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let compact = if should_skip_root_size_tree(&item.path) {
            "-".to_string()
        } else {
            let bytes = size_bytes_for_result(&item, context.opts, cache);
            format_size_compact_3(bytes)
        };
        let path_display = render_styled_path(&item, context);
        out.push(format!(
            "{}\t{}",
            style_size(&compact, context.use_style),
            path_display
        ));
    }
    out
}

pub(crate) fn style_size(size: &str, use_style: bool) -> String {
    if use_style {
        format!("\x1b[1;96m{}\x1b[0m", size)
    } else {
        size.to_string()
    }
}

pub(crate) fn counts_summary_transform(
    items: Vec<SearchResult>,
    show_header: bool,
    context: &mut RenderContext<'_>,
) -> Vec<String> {
    let mut counts: HashMap<String, u64> = HashMap::new();
    for item in items {
        let mut p = item.path.trim_end_matches('/').to_string();
        let d = if let Some(idx) = p.rfind('/') {
            p.truncate(idx);
            if p.is_empty() {
                "/".to_string()
            } else {
                p
            }
        } else {
            ".".to_string()
        };
        *counts.entry(d).or_insert(0) += 1;
    }
    let mut rows: Vec<(String, u64)> = counts.into_iter().collect();
    rows.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut out = Vec::new();
    if show_header {
        out.push(format!("{:>7}  {}", "COUNT", "FOLDER"));
    }
    for (folder, n) in rows {
        let folder_item = SearchResult {
            path: folder,
            path_encoded: false,
            is_dir: true,
            is_symlink: false,
            metadata: None,
            indexed_activity_nanos: None,
            indexed_size: None,
        };
        let folder_display = render_styled_path(&folder_item, context);
        let count_display = style_size(&format!("{:>7}", n), context.use_style);
        out.push(format!("{}  {}", count_display, folder_display));
    }
    out
}

pub(crate) fn parse_ls_colors() -> ColorSpec {
    fsx::colors::parse_ls_colors_value(&env::var("LS_COLORS").unwrap_or_default())
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn parse_ls_colors_value(spec: &str) -> ColorSpec {
    fsx::colors::parse_ls_colors_value(spec)
}

pub(crate) fn default_color_spec() -> ColorSpec {
    fsx::colors::default_color_spec()
}

#[derive(Default)]
struct RenderFacts {
    target_is_dir: bool,
    executable: bool,
}

impl RenderFacts {
    fn collect(res: &SearchResult, style: bool, classify: bool, colors: &ColorSpec) -> Self {
        Self::with_lookup(res, style, classify, colors, |follow| {
            let path = result_path(&res.path, res.path_encoded);
            if follow {
                fs::metadata(path).ok()
            } else {
                fs::symlink_metadata(path).ok()
            }
        })
    }

    fn with_lookup(
        res: &SearchResult,
        style: bool,
        classify: bool,
        colors: &ColorSpec,
        lookup: impl FnOnce(bool) -> Option<fs::Metadata>,
    ) -> Self {
        let has_exec = |metadata: &fs::Metadata| metadata.permissions().mode() & 0o111 != 0;
        if res.is_dir {
            return Self {
                target_is_dir: true,
                executable: false,
            };
        }
        if res.is_symlink {
            let link_color = colors.link_color();
            if !style || link_color != "target" {
                return Self::default();
            }
            let target = lookup(true);
            return Self {
                target_is_dir: target
                    .as_ref()
                    .or(res.metadata.as_ref())
                    .is_some_and(fs::Metadata::is_dir),
                executable: res
                    .metadata
                    .as_ref()
                    .or(target.as_ref())
                    .is_some_and(has_exec),
            };
        }
        // Indexed results omit mode bits. Read them once, only if a consumer
        // of this row needs them. Preserve the stored kind and the existing
        // treatment of special files when an indexed row has no metadata.
        let executable = if style || classify {
            match res.metadata.as_ref() {
                Some(metadata) => has_exec(metadata),
                None => lookup(false).as_ref().is_some_and(has_exec),
            }
        } else {
            false
        };
        Self {
            target_is_dir: false,
            executable,
        }
    }
}

#[cfg(all(test, feature = "index"))]
pub(crate) fn color_code_for_path<'a>(
    res: &SearchResult,
    colors: &'a ColorSpec,
) -> Option<&'a str> {
    color_with_facts(res, colors, &RenderFacts::collect(res, true, false, colors))
}

fn color_with_facts<'a>(
    res: &SearchResult,
    colors: &'a ColorSpec,
    facts: &RenderFacts,
) -> Option<&'a str> {
    fsx::colors::color_code_for_path(
        &res.path,
        res.is_dir,
        res.is_symlink,
        facts.target_is_dir,
        facts.executable,
        colors,
    )
}

#[cfg(all(test, feature = "index"))]
pub(crate) fn decorator_for_res(res: &SearchResult) -> Option<char> {
    decorator_with_facts(
        res,
        &RenderFacts::collect(res, false, true, &default_color_spec()),
    )
}

fn decorator_with_facts(res: &SearchResult, facts: &RenderFacts) -> Option<char> {
    if res.is_symlink {
        return Some('@');
    }
    if res.is_dir {
        return if res.path.ends_with('/') {
            None
        } else {
            Some('/')
        };
    }
    if let Some(m) = &res.metadata {
        let ft = m.file_type();
        if ft.is_fifo() {
            return Some('|');
        }
        if ft.is_socket() {
            return Some('=');
        }
    }
    facts.executable.then_some('*')
}

#[cfg(test)]
mod render_fact_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn indexed_decoration_and_color_share_one_lookup_and_follow_only_target_links() {
        let fixture = tempfile::tempdir().unwrap();
        let script = fixture.path().join("script");
        fs::write(&script, b"").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut row = SearchResult {
            path: "script".into(),
            path_encoded: false,
            is_dir: false,
            is_symlink: false,
            metadata: None,
            indexed_activity_nanos: None,
            indexed_size: None,
        };
        let colors = parse_ls_colors_value("ex=32:fi=34:ln=36");
        let mut calls = 0;
        let facts = RenderFacts::with_lookup(&row, true, true, &colors, |follow| {
            assert!(!follow);
            calls += 1;
            Some(fs::symlink_metadata(&script).unwrap())
        });
        assert_eq!(decorator_with_facts(&row, &facts), Some('*'));
        assert_eq!(color_with_facts(&row, &colors, &facts), Some("32"));
        assert_eq!(calls, 1);
        RenderFacts::with_lookup(&row, false, false, &colors, |_| {
            panic!("plain output must not ask for metadata")
        });

        row.is_symlink = true;
        let facts = RenderFacts::with_lookup(&row, true, true, &colors, |_| {
            panic!("fixed link color must not follow the link")
        });
        assert_eq!(decorator_with_facts(&row, &facts), Some('@'));
        assert_eq!(color_with_facts(&row, &colors, &facts), Some("36"));
        let target_colors = parse_ls_colors_value("ln=target:di=35:fi=34");
        let facts = RenderFacts::with_lookup(&row, true, true, &target_colors, |follow| {
            assert!(follow);
            Some(fs::metadata(fixture.path()).unwrap())
        });
        assert_eq!(decorator_with_facts(&row, &facts), Some('@'));
        assert_eq!(color_with_facts(&row, &target_colors, &facts), Some("35"));
        let dangling = RenderFacts::with_lookup(&row, true, true, &target_colors, |_| None);
        assert_eq!(
            color_with_facts(&row, &target_colors, &dangling),
            Some("34")
        );
    }
}

pub(crate) const MATCH_HIGHLIGHT_CODE: &str = "1;91";

pub(crate) fn compile_highlight_spec(
    patterns: &[(String, bool)],
    case_sensitive: bool,
) -> Result<HighlightSpec, String> {
    let mut prefix_rules = Vec::new();
    let mut leaf_rules = Vec::new();
    for (raw, full_path_match) in patterns {
        let re = RegexBuilder::new(raw)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| format!("Invalid regex: {}", e))?;
        if *full_path_match {
            prefix_rules.push(re.clone());
        }
        leaf_rules.push(re);
    }
    Ok(HighlightSpec {
        prefix_rules,
        leaf_rules,
    })
}

pub(crate) fn merge_match_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut merged = Vec::with_capacity(ranges.len());
    let mut current = ranges[0];
    for (start, end) in ranges.into_iter().skip(1) {
        if start <= current.1 {
            current.1 = current.1.max(end);
        } else {
            merged.push(current);
            current = (start, end);
        }
    }
    merged.push(current);
    merged
}

pub(crate) fn colorize_segment_with_highlights(
    text: &str,
    base_code: Option<&str>,
    rules: &[Regex],
) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut ranges = Vec::new();
    for re in rules {
        for m in re.find_iter(text) {
            ranges.push((m.start(), m.end()));
        }
    }
    let ranges = merge_match_ranges(ranges);
    if ranges.is_empty() {
        return match base_code {
            Some(code) => format!("\x1b[{}m{}\x1b[0m", code, text),
            None => text.to_string(),
        };
    }
    let mut out = String::with_capacity(text.len() + ranges.len() * 16);
    if let Some(code) = base_code {
        out.push_str("\x1b[");
        out.push_str(code);
        out.push('m');
    }
    let mut cursor = 0;
    for (start, end) in ranges {
        if start > cursor {
            out.push_str(&text[cursor..start]);
        }
        out.push_str("\x1b[");
        out.push_str(MATCH_HIGHLIGHT_CODE);
        out.push('m');
        out.push_str(&text[start..end]);
        out.push_str("\x1b[0m");
        if let Some(code) = base_code {
            out.push_str("\x1b[");
            out.push_str(code);
            out.push('m');
        }
        cursor = end;
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out.push_str("\x1b[0m");
    out
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn encode_file_uri_path(path: &str) -> String {
    fsx::terminal::encode_file_uri_path(Path::new(path))
        .and_then(|uri| uri.strip_prefix("file://").map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn parent_file_uri(prefix: &str, leaf_path: &str) -> String {
    let encoded_leaf = encode_file_uri_path(leaf_path);
    parent_file_uri_encoded(prefix, &encoded_leaf)
}

#[cfg(test)]
#[allow(dead_code)]
fn parent_file_uri_encoded(prefix: &str, encoded_leaf: &str) -> String {
    let encoded_prefix = encode_file_uri_path(prefix);
    format!("file://{}?select={}", encoded_prefix, encoded_leaf)
}

#[derive(Default)]
pub(crate) struct RenderCache {
    pub(crate) hyperlinks: fsx::terminal::HyperlinkCache,
}

pub(crate) struct RenderContext<'a> {
    pub(crate) use_style: bool,
    pub(crate) add_decorator: bool,
    pub(crate) colors: &'a ColorSpec,
    pub(crate) opts: &'a Options,
    pub(crate) highlight: Option<&'a HighlightSpec>,
    pub(crate) cache: &'a mut RenderCache,
}

pub(crate) fn render_styled_path(res: &SearchResult, context: &mut RenderContext<'_>) -> String {
    let facts = RenderFacts::collect(
        res,
        context.use_style,
        context.add_decorator,
        context.colors,
    );
    let mut display_path = escape_terminal_text(&res.path);
    if context.add_decorator {
        if let Some(d) = decorator_with_facts(res, &facts) {
            if !display_path.ends_with(d) {
                display_path.to_mut().push(d);
            }
        }
    }
    let display_path = display_path.as_ref();
    let (prefix, leaf) = if display_path.ends_with('/') {
        let core = display_path.trim_end_matches('/');
        if let Some((p, l)) = core.rsplit_once('/') {
            (format!("{}/", p), format!("{}/", l))
        } else {
            (String::new(), display_path.to_string())
        }
    } else if let Some((p, l)) = display_path.rsplit_once('/') {
        (format!("{}/", p), l.to_string())
    } else {
        (String::new(), display_path.to_string())
    };
    if !context.use_style {
        let (plain_prefix, plain_leaf) = if let Some(spec) = context.highlight {
            (
                colorize_segment_with_highlights(&prefix, None, &spec.prefix_rules),
                colorize_segment_with_highlights(&leaf, None, &spec.leaf_rules),
            )
        } else {
            (prefix.to_string(), leaf.to_string())
        };
        if context.opts.hyperlinks {
            return hyperlink_path(
                &plain_prefix,
                &plain_leaf,
                &res.path,
                res.path_encoded,
                context.cache,
            );
        }
        return format!("{}{}", plain_prefix, plain_leaf);
    }
    let leaf_code = color_with_facts(res, context.colors, &facts);
    let leaf_colored = if let Some(spec) = context.highlight {
        colorize_segment_with_highlights(&leaf, leaf_code, &spec.leaf_rules)
    } else if let Some(leaf_code) = leaf_code {
        format!("\x1b[{}m{}\x1b[0m", leaf_code, leaf)
    } else {
        leaf.to_string()
    };
    let prefix_colored = if prefix.is_empty() {
        String::new()
    } else if let Some(spec) = context.highlight {
        colorize_segment_with_highlights(
            &prefix,
            Some(context.colors.color_prefix_dir.as_str()),
            &spec.prefix_rules,
        )
    } else {
        format!("\x1b[{}m{}\x1b[0m", context.colors.color_prefix_dir, prefix)
    };
    if context.opts.hyperlinks {
        return hyperlink_path(
            &prefix_colored,
            &leaf_colored,
            &res.path,
            res.path_encoded,
            context.cache,
        );
    }
    if prefix.is_empty() {
        leaf_colored
    } else {
        format!("{}{}", prefix_colored, leaf_colored)
    }
}

fn hyperlink_path(
    prefix: &str,
    leaf: &str,
    path: &str,
    encoded: bool,
    render_cache: &mut RenderCache,
) -> String {
    let mut output = String::with_capacity(prefix.len() + leaf.len() + path.len() + 96);
    render_cache.hyperlinks.append_split_path_link(
        &mut output,
        &result_path(path, encoded),
        prefix,
        leaf,
    );
    output
}

pub(crate) fn final_transform(
    items: Vec<SearchResult>,
    opts: &Options,
    use_style: bool,
    stdout_is_tty: bool,
    colors: &ColorSpec,
    cache: &mut DirStatsCache,
    highlight: Option<&HighlightSpec>,
) -> Vec<String> {
    final_transform_with_dirsizes(
        items,
        opts,
        use_style,
        stdout_is_tty,
        colors,
        cache,
        highlight,
        |_, _| {},
    )
}

pub(crate) fn final_transform_with_dirsizes(
    items: Vec<SearchResult>,
    opts: &Options,
    use_style: bool,
    stdout_is_tty: bool,
    colors: &ColorSpec,
    cache: &mut DirStatsCache,
    highlight: Option<&HighlightSpec>,
    populate: impl FnOnce(&[SearchResult], &mut DirStatsCache),
) -> Vec<String> {
    let items = absolute_paths_transform(items, opts);
    cache_transform(&items, opts);
    let mut render_cache = RenderCache::default();
    let add_decorators = stdout_is_tty || opts.classify;
    if opts.counts {
        let mut context = RenderContext {
            use_style,
            add_decorator: add_decorators,
            colors,
            opts,
            highlight,
            cache: &mut render_cache,
        };
        let mut lines = counts_summary_transform(items, stdout_is_tty, &mut context);
        if opts.reverse {
            lines.reverse();
        }
        return lines;
    }
    let mut items = if opts.sort_field == Some(SortField::Size) {
        populate(&items, cache);
        precompute_dirsize_cache(&items, opts, cache);
        sort_results(items, opts, cache)
    } else {
        let items = sort_results(items, opts, cache);
        populate(&items, cache);
        precompute_dirsize_cache(&items, opts, cache);
        items
    };
    if opts.reverse {
        items.reverse();
    }
    let mut context = RenderContext {
        use_style,
        add_decorator: add_decorators,
        colors,
        opts,
        highlight,
        cache: &mut render_cache,
    };
    if opts.sizes {
        return sizes_transform(items, cache, &mut context);
    }
    let mut out = Vec::new();
    if opts.long_format {
        for item_str in add_info_transform(items, cache, &mut context) {
            out.push(item_str);
        }
    } else {
        for res in items {
            out.push(render_styled_path(&res, &mut context));
        }
    }
    out
}
