mod totals;
pub(crate) use totals::*;
mod cache;
pub(crate) use cache::*;
mod style;
pub(crate) use style::*;

use super::filesystem::{normalize_dir_key, should_skip_root_size_tree};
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
        super::model::ColorWhen::Auto => fsx::terminal::auto_color(stdout_is_tty),
        super::model::ColorWhen::Always => true,
        super::model::ColorWhen::Never => false,
    }
}

pub(crate) fn path_text(path: &str, encoded: bool, lossless: bool) -> Cow<'_, str> {
    if encoded && !lossless && path.contains('%') {
        Cow::Owned(
            fsx::decode_lossless_path(path)
                .to_string_lossy()
                .into_owned(),
        )
    } else if !encoded && lossless {
        Cow::Owned(fsx::encode_lossless_path(std::path::Path::new(path)))
    } else {
        Cow::Borrowed(path)
    }
}

pub(crate) fn escape_terminal_text(text: &str) -> Cow<'_, str> {
    fsx::terminal::escape_terminal_text(text)
}

pub(crate) fn can_stream_direct(opts: &Options, use_style: bool) -> bool {
    !use_style
        && !opts.cache_output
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
        let mut bytes = item
            .metadata
            .as_ref()
            .map(|metadata| metadata.len())
            .or(item.indexed_size)
            .unwrap_or(0);
        let mut human_size = format_size_iec(bytes);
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
                    bytes = stats.bytes;
                    human_size = stats.human;
                    extra = format!(" {}", stats.files);
                }
            }
        }
        let path_display = render_styled_path(&item, context);
        max_size_width = max_size_width.max(human_size.len());
        rows.push((dt_str, human_size, bytes, extra, path_display));
    }
    let mut out = Vec::with_capacity(rows.len());
    for (dt_str, human_size, bytes, extra, path_display) in rows {
        let size_display = fsx::terminal::size_field(&human_size, bytes, context.use_style);
        let date_display = fsx::terminal::dim_text(&dt_str, context.use_style);
        out.push(format!(
            "{date_display} {size_display:>max_size_width$}{extra} {path_display}"
        ));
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
        let path_display = render_styled_path(&item, context);
        if should_skip_root_size_tree(&item.path) {
            out.push(format!("-\t{path_display}"));
        } else {
            let bytes = size_bytes_for_result(&item, context.opts, cache);
            let compact = format_size_compact_3(bytes);
            let field = fsx::terminal::size_field(&compact, bytes, context.use_style);
            out.push(format!("{field}\t{path_display}"));
        }
    }
    out
}

fn style_count(count: &str, use_style: bool) -> String {
    if use_style {
        format!("\x1b[1;96m{count}\x1b[0m")
    } else {
        count.to_string()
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
        let count_display = style_count(&format!("{:>7}", n), context.use_style);
        out.push(format!("{}  {}", count_display, folder_display));
    }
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
    let natural = path_text(&res.path, res.path_encoded, context.opts.lossless_paths);
    let mut display_path = escape_terminal_text(&natural);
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
) -> Result<Vec<String>, String> {
    final_transform_with_dirsizes(
        items,
        opts,
        crate::app::presentation::OutputMode {
            use_style,
            stdout_is_tty,
        },
        colors,
        cache,
        highlight,
        |_, _| {},
    )
}

#[derive(Clone, Copy, Default)]
pub(crate) struct OutputMode {
    pub(crate) use_style: bool,
    pub(crate) stdout_is_tty: bool,
}

pub(crate) fn final_transform_with_dirsizes(
    items: Vec<SearchResult>,
    opts: &Options,
    OutputMode {
        use_style,
        stdout_is_tty,
    }: OutputMode,
    colors: &ColorSpec,
    cache: &mut DirStatsCache,
    highlight: Option<&HighlightSpec>,
    populate: impl FnOnce(&[SearchResult], &mut DirStatsCache),
) -> Result<Vec<String>, String> {
    let items = absolute_paths_transform(items, opts);
    cache_transform(&items, opts)?;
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
        return Ok(lines);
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
        return Ok(sizes_transform(items, cache, &mut context));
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
    Ok(out)
}
