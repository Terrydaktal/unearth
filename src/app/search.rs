use super::filesystem::{
    initialize_search_workers, root_prefers_single_thread, LiveWalk, PathInfo,
};
use super::model::{
    ColorSpec, ContainsAllSpec, DirStatsCache, Options, SearchDirMode, SearchResult, SearchRun,
    SortField, TypeFlag,
};
use super::patterns::{
    expand_home_path, parse_name_pattern, parse_search_dir, pattern_prefers_full_path,
    term_selectivity_score,
};
use super::presentation::{
    cache_raw_record_path, can_stream_direct, can_stream_rendered, compile_highlight_spec,
    escape_terminal_text, final_transform, init_raw_cache_state, preliminary_path_sort_needed,
    render_styled_path, style_enabled, RenderCache, RenderContext,
};
use super::streaming::StreamingWriter;
use super::LiveScanStatus;
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct TimeoutGuard {
    timer: Option<(Sender<()>, std::thread::JoinHandle<()>)>,
}

impl TimeoutGuard {
    fn new(duration: Option<std::time::Duration>, flag: Arc<AtomicBool>) -> Self {
        let Some(duration) = duration else {
            // The normal, unlimited search needs no timer thread or channel.
            return Self { timer: None };
        };
        // An already-expired deadline must not depend on the timer thread
        // winning a scheduling race against an empty or very small walk.
        if duration.is_zero() {
            flag.store(true, Ordering::Relaxed);
            return Self { timer: None };
        }
        let (cancel, receiver) = bounded(0);
        let join = std::thread::spawn(move || {
            if receiver.recv_timeout(duration).is_err() {
                flag.store(true, Ordering::Relaxed);
            }
        });
        Self {
            timer: Some((cancel, join)),
        }
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        if let Some((cancel, join)) = self.timer.take() {
            let _ = cancel.send(());
            let _ = join.join();
        }
    }
}

/// A root-discovery walk finishes before its results are consumed, so this
/// channel must not apply backpressure. The discovered roots must be retained
/// for the second-stage search in any case.
fn deferred_walk_channel<T>() -> (Sender<T>, Receiver<T>) {
    unbounded()
}

enum SearchRoots {
    One(PathBuf),
    Pattern(Regex),
}

impl SearchRoots {
    fn from_options(opts: &Options) -> Result<Self, String> {
        match opts
            .positional
            .get(1)
            .map(|s| parse_search_dir(s, opts.regex_mode, opts.force_pattern_mode))
        {
            None => Ok(Self::One(PathBuf::from("."))),
            Some(SearchDirMode::Path(path)) => Ok(Self::One(path.into())),
            Some(SearchDirMode::Pattern(pattern)) => RegexBuilder::new(&pattern)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map(Self::Pattern)
                .map_err(|e| format!("Invalid search-directory regex: {e}")),
        }
    }

    fn visit(self, walk: LiveWalk<'_>, run: impl Fn(&LiveWalk<'_>, PathBuf) + Sync + Send) {
        match self {
            Self::One(root) => run(&walk, root),
            Self::Pattern(pattern) => {
                // Discover raw names, never display strings. Discovery is
                // recursive even when the requested listings are shallow.
                let (sender, rx) = deferred_walk_channel();
                LiveWalk {
                    regex: &pattern,
                    catch_all: false,
                    kind: Some(TypeFlag::Dir),
                    recursive: true,
                    ..walk
                }
                .paths("/".into(), &sender);
                drop(sender);
                rx.into_iter().par_bridge().for_each(|chunk| {
                    for root in chunk {
                        if walk.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let serial = walk.serial
                            || (!walk.options.threads_explicit
                                && root_prefers_single_thread(&root.path));
                        run(&LiveWalk { serial, ..walk }, root.path);
                    }
                });
            }
        }
    }
}

pub(crate) fn run_standard(
    opts: &Options,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
) -> Result<SearchRun, String> {
    let scan_status = LiveScanStatus::default();
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let name = parse_name_pattern(&opts.positional[0], opts.regex_mode);
    let mut type_flag = name.type_flag;
    if opts.force_dir {
        type_flag = Some(TypeFlag::Dir);
    }
    if opts.force_file {
        type_flag = Some(TypeFlag::File);
    }
    let stream_direct = can_stream_direct(opts, use_style);
    let re = RegexBuilder::new(&name.regex)
        .case_insensitive(!opts.case_sensitive)
        .build()
        .map_err(|e| format!("Invalid regex: {}", e))?;
    let is_catch_all = matches!(name.regex.as_str(), ".*" | "^.*$" | "(?s:.*)" | "^(?s:.*)$");
    let roots = SearchRoots::from_options(opts)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if super::plain::eligible(opts, use_style) {
        if let SearchRoots::One(root) = roots {
            return super::plain::search(opts, root, &re, type_flag, false);
        }
    }
    let root_serial = initialize_search_workers(opts, None);
    let timeout_triggered = Arc::new(AtomicBool::new(false));
    let _timeout_guard = TimeoutGuard::new(opts.timeout_dur, timeout_triggered.clone());

    if stream_direct {
        let (tx, rx) = bounded::<Vec<PathInfo>>(64);
        let opts_clone = opts.clone();
        let timeout_walk = timeout_triggered.clone();
        let scan_status_walk = scan_status.clone();
        rayon::spawn(move || {
            roots.visit(
                LiveWalk {
                    options: &opts_clone,
                    regex: &re,
                    catch_all: is_catch_all,
                    full_path: false,
                    kind: type_flag,
                    recursive: !opts_clone.no_recurse,
                    serial: root_serial,
                    stop: &timeout_walk,
                    status: &scan_status_walk,
                },
                |walk, root| walk.paths(root, &tx),
            );
        });
        let stdout = io::stdout();
        let mut lock = StreamingWriter::new(128 * 1024, stdout.lock());
        let mut emitted = 0usize;
        let mut stopped_by_limit = false;

        while let Some(chunk) = lock.next_batch(&rx).map_err(|e| e.to_string())? {
            for info in chunk {
                if opts.limit.is_some_and(|limit| emitted >= limit) {
                    continue;
                }
                let path_encoded = opts.lossless_paths;
                let raw_path = if path_encoded {
                    fsx::encode_lossless_path(&info.path)
                } else {
                    info.path.to_string_lossy().into_owned()
                };
                let display_path = escape_terminal_text(&raw_path);
                lock.write_all(display_path.as_bytes())
                    .map_err(|e| e.to_string())?;
                if info.is_dir && !info.path.as_os_str().as_bytes().ends_with(b"/") {
                    lock.write_all(b"/").map_err(|e| e.to_string())?;
                }
                lock.write_all(b"\n").map_err(|e| e.to_string())?;
                lock.finish_row().map_err(|e| e.to_string())?;
                emitted += 1;
                if opts.limit.is_some_and(|limit| emitted >= limit) {
                    timeout_triggered.store(true, Ordering::Relaxed);
                    stopped_by_limit = true;
                }
            }
            lock.flush_if_due().map_err(|e| e.to_string())?;
        }

        lock.flush().map_err(|e| e.to_string())?;
        return Ok(SearchRun {
            lines: Vec::new(),
            timed_out: timeout_triggered.load(Ordering::Relaxed) && !stopped_by_limit,
            incomplete: scan_status.is_incomplete(),
        });
    }

    let mut results = Vec::new();
    let needs_metadata = opts.long_format
        || opts.classify
        || stdout_is_tty
        || matches!(opts.sort_field, Some(SortField::Date | SortField::Size))
        || opts.sizes;
    let (tx, rx) = bounded::<Vec<SearchResult>>(64);
    let opts_clone = opts.clone();
    let timeout_walk = timeout_triggered.clone();
    let scan_status_walk = scan_status.clone();
    rayon::spawn(move || {
        roots.visit(
            LiveWalk {
                options: &opts_clone,
                regex: &re,
                catch_all: is_catch_all,
                full_path: false,
                kind: type_flag,
                recursive: !opts_clone.no_recurse,
                serial: root_serial,
                stop: &timeout_walk,
                status: &scan_status_walk,
            },
            |walk, root| walk.results(root, &tx, needs_metadata),
        );
    });
    let highlight_spec = if opts.highlight_match {
        Some(compile_highlight_spec(
            &[(name.regex.clone(), false)],
            opts.case_sensitive,
        )?)
    } else {
        None
    };
    if can_stream_rendered(opts) {
        return stream_rendered_results(
            rx,
            opts,
            colors,
            crate::app::presentation::OutputMode {
                use_style,
                stdout_is_tty,
            },
            highlight_spec.as_ref(),
            &timeout_triggered,
            &scan_status,
        );
    }
    for chunk in rx {
        results.extend(chunk);
    }
    let mut uncached;
    let opts = if opts.cache_output
        && (scan_status.is_incomplete() || timeout_triggered.load(Ordering::Relaxed))
    {
        uncached = opts.clone();
        uncached.cache_output = false;
        &uncached
    } else {
        opts
    };
    Ok(SearchRun {
        lines: final_transform(
            results,
            opts,
            use_style,
            stdout_is_tty,
            colors,
            cache,
            highlight_spec.as_ref(),
        )?,
        timed_out: timeout_triggered.load(Ordering::Relaxed),
        incomplete: scan_status.is_incomplete(),
    })
}

fn stream_rendered_results(
    batches: Receiver<Vec<SearchResult>>,
    opts: &Options,
    colors: &ColorSpec,
    super::presentation::OutputMode {
        use_style,
        stdout_is_tty,
    }: super::presentation::OutputMode,
    highlight: Option<&super::model::HighlightSpec>,
    stop: &AtomicBool,
    status: &LiveScanStatus,
) -> Result<SearchRun, String> {
    let stdout = io::stdout();
    let mut output = StreamingWriter::new(64 * 1024, stdout.lock());
    let mut render_cache = RenderCache::default();
    let mut cache_state = init_raw_cache_state(opts)?;
    let mut context = RenderContext {
        use_style,
        add_decorator: stdout_is_tty || opts.classify,
        colors,
        opts,
        highlight,
        cache: &mut render_cache,
    };
    let mut emitted = 0usize;
    let mut limited = opts.limit == Some(0);
    if limited && !opts.cache_output {
        stop.store(true, Ordering::Relaxed);
    }
    while let Some(batch) = output.next_batch(&batches).map_err(|e| e.to_string())? {
        for row in batch {
            if let Some(state) = cache_state.as_mut() {
                cache_raw_record_path(&row.path, row.is_dir, row.path_encoded, state)?;
            }
            if limited {
                continue;
            }
            let text = render_styled_path(&row, &mut context);
            writeln!(output, "{text}").map_err(|e| e.to_string())?;
            output.finish_row().map_err(|e| e.to_string())?;
            emitted += 1;
            if opts.limit.is_some_and(|limit| emitted >= limit) {
                limited = true;
                if !opts.cache_output {
                    stop.store(true, Ordering::Relaxed);
                }
            }
        }
        output.flush_if_due().map_err(|e| e.to_string())?;
    }
    output.flush().map_err(|e| e.to_string())?;
    if let Some(state) =
        cache_state.filter(|_| !status.is_incomplete() && !stop.load(Ordering::Relaxed))
    {
        state
            .cache
            .finish()
            .map_err(|e| format!("unearth: cannot publish raw path cache: {e}"))?;
    }
    Ok(SearchRun {
        lines: Vec::new(),
        timed_out: stop.load(Ordering::Relaxed) && (!limited || opts.cache_output),
        incomplete: status.is_incomplete(),
    })
}

pub(crate) fn run_contains_all(
    opts: &Options,
    spec: ContainsAllSpec,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
) -> Result<SearchRun, String> {
    let scan_status = LiveScanStatus::default();
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let timeout_triggered = Arc::new(AtomicBool::new(false));
    let _timeout_guard = TimeoutGuard::new(opts.timeout_dur, timeout_triggered.clone());

    let mut type_flag = if opts.force_dir {
        Some(TypeFlag::Dir)
    } else if opts.force_file {
        Some(TypeFlag::File)
    } else {
        None
    };
    let mut term_specs: Vec<(String, i64)> = Vec::new();
    for p in &spec.terms {
        let parsed = parse_name_pattern(p, opts.regex_mode);
        if parsed.type_flag == Some(TypeFlag::Dir) && !opts.force_file {
            type_flag = Some(TypeFlag::Dir);
        }
        term_specs.push((parsed.regex, term_selectivity_score(p, opts.regex_mode)));
    }
    term_specs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)))
    });
    let regexes: Vec<String> = term_specs.into_iter().map(|(rx, _)| rx).collect();
    if regexes.is_empty() {
        return Ok(SearchRun {
            lines: Vec::new(),
            timed_out: false,
            incomplete: scan_status.is_incomplete(),
        });
    }
    let compiled_regexes: Vec<Regex> = regexes
        .iter()
        .map(|pattern| {
            RegexBuilder::new(pattern)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {}", e))
        })
        .collect::<Result<_, _>>()?;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    if compiled_regexes.len() == 1
        && !opts.force_full
        && super::plain::eligible(opts, use_style)
        && spec.root.symlink_metadata().is_ok_and(|m| m.is_dir())
    {
        return super::plain::search(opts, spec.root, &compiled_regexes[0], type_flag, true);
    }
    let root_serial = initialize_search_workers(opts, Some(&spec));
    let first_re = compiled_regexes[0].clone();
    let is_catch_all = matches!(regexes[0].as_str(), ".*" | "^.*$" | "(?s:.*)" | "^(?s:.*)$");
    let needs_metadata = opts.long_format
        || opts.classify
        || stdout_is_tty
        || matches!(opts.sort_field, Some(SortField::Date | SortField::Size))
        || opts.sizes;
    let (tx, rx) = bounded::<Vec<SearchResult>>(64);
    let opts_clone = opts.clone();
    let root = spec.root.clone();
    let timeout_walk = timeout_triggered.clone();
    let scan_status_walk = scan_status.clone();
    rayon::spawn(move || {
        LiveWalk {
            options: &opts_clone,
            regex: &first_re,
            catch_all: is_catch_all,
            full_path: opts_clone.force_full,
            kind: type_flag,
            recursive: !opts_clone.no_recurse,
            serial: root_serial,
            stop: &timeout_walk,
            status: &scan_status_walk,
        }
        .results(root, &tx, needs_metadata);
    });

    let mut rows = Vec::new();
    for chunk in rx {
        for row in chunk {
            let text = super::presentation::path_text(&row.path, row.path_encoded, false);
            let base = text.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            let matches = if opts.force_full {
                compiled_regexes.iter().all(|re| re.is_match(&text))
                    && (regexes.len() == 1 || compiled_regexes.iter().any(|re| re.is_match(base)))
            } else {
                compiled_regexes.iter().all(|re| re.is_match(base))
            };
            if matches {
                rows.push(row);
            }
        }
    }
    if preliminary_path_sort_needed(opts) {
        rows.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let highlight_spec = if opts.highlight_match {
        let highlight_patterns: Vec<(String, bool)> = regexes
            .iter()
            .cloned()
            .map(|rx| (rx, opts.force_full))
            .collect();
        Some(compile_highlight_spec(
            &highlight_patterns,
            opts.case_sensitive,
        )?)
    } else {
        None
    };

    let mut uncached;
    let opts = if opts.cache_output
        && (scan_status.is_incomplete() || timeout_triggered.load(Ordering::Relaxed))
    {
        uncached = opts.clone();
        uncached.cache_output = false;
        &uncached
    } else {
        opts
    };
    Ok(SearchRun {
        lines: final_transform(
            rows,
            opts,
            use_style,
            stdout_is_tty,
            colors,
            cache,
            highlight_spec.as_ref(),
        )?,
        timed_out: timeout_triggered.load(Ordering::Relaxed),
        incomplete: scan_status.is_incomplete(),
    })
}

pub(crate) fn run_full(
    opts: &Options,
    cache: &mut DirStatsCache,
    colors: &ColorSpec,
) -> Result<SearchRun, String> {
    let root_serial = initialize_search_workers(opts, None);
    let scan_status = LiveScanStatus::default();
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let mut search_root = ".".to_string();
    let mut patterns = opts.positional.clone();
    if opts.positional.len() > 1 {
        if let Some(last) = opts.positional.last() {
            let expanded = expand_home_path(last);
            if Path::new(&expanded).is_dir() {
                search_root = expanded;
                patterns.pop();
            }
        }
    }
    let mut type_flag = if opts.force_dir {
        Some(TypeFlag::Dir)
    } else if opts.force_file {
        Some(TypeFlag::File)
    } else {
        None
    };
    let mut pattern_specs: Vec<(String, bool)> = Vec::new();
    for p in &patterns {
        let parsed = parse_name_pattern(p, opts.regex_mode);
        if parsed.type_flag == Some(TypeFlag::Dir) && !opts.force_file {
            type_flag = Some(TypeFlag::Dir);
        }
        pattern_specs.push((parsed.regex, pattern_prefers_full_path(p, opts.regex_mode)));
    }
    if pattern_specs.is_empty() {
        return Ok(SearchRun {
            lines: Vec::new(),
            timed_out: false,
            incomplete: false,
        });
    }
    let compiled_regexes: Vec<Regex> = pattern_specs
        .iter()
        .map(|(pattern, _)| {
            RegexBuilder::new(pattern)
                .case_insensitive(!opts.case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {}", e))
        })
        .collect::<Result<_, _>>()?;
    let re = compiled_regexes[0].clone();
    let timeout_triggered = Arc::new(AtomicBool::new(false));
    let _timeout_guard = TimeoutGuard::new(opts.timeout_dur, timeout_triggered.clone());
    let (tx, rx) = bounded::<Vec<SearchResult>>(64);
    let opts_clone = opts.clone();
    let is_catch_all = matches!(
        pattern_specs[0].0.as_str(),
        ".*" | "^.*$" | "(?s:.*)" | "^(?s:.*)$"
    );
    let first_full_path_match = pattern_specs[0].1;
    let timeout_walk = timeout_triggered.clone();
    let scan_status_walk = scan_status.clone();
    rayon::spawn(move || {
        LiveWalk {
            options: &opts_clone,
            regex: &re,
            catch_all: is_catch_all,
            full_path: first_full_path_match,
            kind: type_flag,
            recursive: !opts_clone.no_recurse,
            serial: root_serial,
            stop: &timeout_walk,
            status: &scan_status_walk,
        }
        .results(
            PathBuf::from(search_root),
            &tx,
            opts_clone.long_format
                || matches!(
                    opts_clone.sort_field,
                    Some(SortField::Date | SortField::Size)
                )
                || opts_clone.sizes
                || opts_clone.classify,
        );
    });
    // Full-path searches with plain output do not need a result buffer. Stream
    // them directly so f/ff do not wait for the complete tree before printing.
    let stream_full = pattern_specs.len() == 1
        && !opts.counts
        && !opts.long_format
        && !opts.sizes
        && opts.sort_field.is_none()
        && !opts.reverse
        && !opts.snapshot_cache
        && !opts.snapshot_refresh
        && !opts.absolute_paths;
    if stream_full {
        let highlight = opts
            .highlight_match
            .then(|| compile_highlight_spec(&pattern_specs, opts.case_sensitive))
            .transpose()?;
        return stream_rendered_results(
            rx,
            opts,
            colors,
            crate::app::presentation::OutputMode {
                use_style,
                stdout_is_tty,
            },
            highlight.as_ref(),
            &timeout_triggered,
            &scan_status,
        );
    }
    let mut rows = Vec::new();
    for chunk in rx {
        rows.extend(chunk);
    }
    for ((_, full_path_match), re_extra) in pattern_specs
        .iter()
        .skip(1)
        .zip(compiled_regexes.iter().skip(1))
    {
        rows.retain(|r| {
            if *full_path_match {
                re_extra.is_match(&r.path)
            } else {
                let base = r
                    .path
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("");
                re_extra.is_match(base)
            }
        });
    }
    if preliminary_path_sort_needed(opts) {
        rows.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let highlight_spec = if opts.highlight_match {
        Some(compile_highlight_spec(&pattern_specs, opts.case_sensitive)?)
    } else {
        None
    };
    let mut uncached;
    let opts = if opts.cache_output
        && (scan_status.is_incomplete() || timeout_triggered.load(Ordering::Relaxed))
    {
        uncached = opts.clone();
        uncached.cache_output = false;
        &uncached
    } else {
        opts
    };
    Ok(SearchRun {
        lines: final_transform(
            rows,
            opts,
            use_style,
            stdout_is_tty,
            colors,
            cache,
            highlight_spec.as_ref(),
        )?,
        timed_out: timeout_triggered.load(Ordering::Relaxed),
        incomplete: scan_status.is_incomplete(),
    })
}

#[cfg(test)]
mod tests {
    use super::{deferred_walk_channel, TimeoutGuard};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn deferred_walk_channel_cannot_fill_before_its_consumer_starts() {
        let (sender, receiver) = deferred_walk_channel();
        for value in 0..65 {
            sender.try_send(value).unwrap();
        }
        assert_eq!(receiver.len(), 65);
    }

    #[test]
    fn no_deadline_creates_no_timer_or_cancellation_channel() {
        let expired = Arc::new(AtomicBool::new(false));
        let guard = TimeoutGuard::new(None, expired.clone());
        assert!(guard.timer.is_none());
        assert!(!expired.load(Ordering::Relaxed));
        drop(guard);
        assert!(!expired.load(Ordering::Relaxed));
    }

    #[test]
    fn zero_deadline_is_expired_before_the_worker_is_scheduled() {
        let expired = Arc::new(AtomicBool::new(false));
        let guard = TimeoutGuard::new(Some(Duration::ZERO), expired.clone());
        assert!(guard.timer.is_none());
        assert!(expired.load(Ordering::Relaxed));
        drop(guard);
    }

    #[test]
    fn explicit_positive_deadline_expires() {
        let expired = Arc::new(AtomicBool::new(false));
        let guard = TimeoutGuard::new(Some(Duration::from_millis(10)), expired.clone());
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !expired.load(Ordering::Relaxed) {
            assert!(
                std::time::Instant::now() < wait_deadline,
                "deadline did not expire"
            );
            std::thread::yield_now();
        }
        drop(guard);
    }

    #[test]
    fn completed_search_cancels_and_joins_its_long_deadline() {
        for _ in 0..64 {
            let expired = Arc::new(AtomicBool::new(false));
            let guard = TimeoutGuard::new(Some(Duration::from_secs(30)), expired.clone());
            assert!(guard.timer.is_some());
            drop(guard);
            assert!(!expired.load(Ordering::Relaxed));
        }
    }
}
