mod selection;
pub(crate) use selection::*;
mod response;
pub(crate) use response::*;
#[cfg(test)]
mod tests;

mod dirsize;
pub(crate) use dirsize::*;
mod recent;
pub(crate) use recent::*;

use super::super::presentation::{
    cache_raw_record_path, can_stream_direct, can_stream_rendered, escape_terminal_text,
    final_transform_with_dirsizes, preliminary_path_sort_needed, render_styled_path, style_enabled,
    RenderCache, RenderContext,
};
use super::super::streaming::StreamingWriter;
use super::super::{patterns::pattern_prefers_full_path, presentation::path_text};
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
    if opts.case_sensitive || opts.timeout_dur.is_some() {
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
        let mut cache_state = init_raw_cache_state(opts)?;
        let mut emitted = 0usize;
        let result =
            read_query_results_with_readiness(&mut reader, |result, next_frame_buffered| {
                if opts.limit.is_some_and(|limit| emitted >= limit) {
                    return Err(QUERY_CONSUMER_STOP.to_string());
                }
                if let Some(state) = cache_state.as_mut() {
                    cache_raw_record_path(&result.path, result.is_dir, result.path_encoded, state)?;
                }
                if opts.index_binary {
                    write_binary_path_record(&mut output, &result.path, result.path_encoded)
                        .map_err(|e| e.to_string())?;
                } else {
                    let display_path =
                        path_text(&result.path, result.path_encoded, opts.lossless_paths);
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
            state
                .cache
                .finish()
                .map_err(|e| format!("unearth: cannot publish raw path cache: {e}"))?;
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
        let mut cache_state = init_raw_cache_state(opts)?;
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
                cache_raw_record_path(&row.path, row.is_dir, row.path_encoded, state)?;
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
            state
                .cache
                .finish()
                .map_err(|e| format!("unearth: cannot publish raw path cache: {e}"))?;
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
            crate::app::presentation::OutputMode {
                use_style,
                stdout_is_tty,
            },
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
        )?,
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
    if opts.live_only || opts.no_recurse || opts.follow_links || opts.respect_ignore {
        return Ok(None);
    }
    let (root, terms) = indexed_root_from_opts(opts, content_spec)?;
    let mut effective;
    let opts = if content_spec.is_some() && opts.force_full && !opts.contains_all {
        effective = opts.clone();
        effective.contains_all = true;
        &effective
    } else {
        opts
    };
    let prepared = if watched_only {
        let Ok(conn) = open_index_db_readonly() else {
            return Ok(None);
        };
        let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
        SearchDatabase {
            root_key: normalize_index_dir(&root),
            root,
            terms,
            conn,
        }
    } else {
        SearchDatabase::open((root, terms))?
    };
    let before = watch_coverage(&prepared.conn, &prepared.root_key, opts);
    if before.is_some() {
        if let Some(result) = run_indexed_via_daemon(opts, &prepared, cache, colors)? {
            return Ok(Some(result));
        }
    }
    let clean =
        before.is_some() && before == watch_coverage(&prepared.conn, &prepared.root_key, opts);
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
    let Selection {
        mut sql,
        sql_params,
        regexes,
    } = selection(&conn, &root_key, &terms, opts)?;
    let covering_root = covering_index_root(&conn, &root_key)?;
    let refresh_root = covering_root.as_deref().unwrap_or(&root_key);
    if !clean_index {
        spawn_index_refresh(refresh_root, opts, covering_root.is_none());
    }
    let stdout_is_tty = io::stdout().is_terminal();
    let use_style = style_enabled(opts, stdout_is_tty);
    let render_stream = can_stream_rendered(opts) && !can_stream_direct(opts, use_style);
    if render_stream {
        // Buffered styled output was lexically sorted by the complete path.
        // Preserve that ordering while letting SQLite spill sorting to disk.
        sql.push_str(" ORDER BY (CASE WHEN d.path = '/' THEN '/' || s.value ELSE d.path || '/' || s.value END) || CASE WHEN e.kind = 1 THEN '/' ELSE '' END COLLATE BINARY");
    }
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params_from_iter(sql_params.iter()), |row| {
            selected_row(row, opts, &root_key, &terms, &regexes)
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
        let mut cache_state = init_raw_cache_state(opts)?;
        let mut emitted = 0usize;

        for row in rows {
            // Rejected SQL candidates still count as scan activity: do not
            // strand a previously accepted row while many candidates fail the
            // final regex, visibility, or path filters.
            lock.flush_if_due().map_err(|e| e.to_string())?;
            let Some(row) = row.map_err(|e| e.to_string())? else {
                continue;
            };
            let path = row.path.as_str();
            let is_dir = row.is_dir;
            let limited = opts.limit.is_some_and(|limit| emitted >= limit);
            if limited && !(render_stream && opts.cache_output) {
                break;
            }
            if let Some(state) = cache_state.as_mut() {
                cache_raw_record_path(path, is_dir, true, state)?;
            }
            if limited {
                continue;
            }
            if render_stream {
                writeln!(lock, "{}", render_styled_path(&row, &mut context))
                    .map_err(|e| e.to_string())?;
            } else if opts.index_binary {
                write_binary_path_record(&mut lock, path, true).map_err(|e| e.to_string())?;
            } else {
                let text = path_text(path, true, opts.lossless_paths);
                let display_path = escape_terminal_text(&text);
                lock.write_all(display_path.as_bytes())
                    .and_then(|_| lock.write_all(b"\n"))
                    .map_err(|e| e.to_string())?;
            }
            emitted += 1;
            lock.finish_row().map_err(|e| e.to_string())?;
        }
        lock.flush().map_err(|e| e.to_string())?;
        if let Some(state) = cache_state {
            state
                .cache
                .finish()
                .map_err(|e| format!("unearth: cannot publish raw path cache: {e}"))?;
        }
        return Ok(SearchRun {
            lines: Vec::new(),
            timed_out: false,
            incomplete: false,
        });
    }

    let mut results = Vec::new();
    for row in rows {
        if let Some(row) = row.map_err(|e| e.to_string())? {
            results.push(row);
        }
    }
    if preliminary_path_sort_needed(opts) {
        results.sort_by(|a, b| a.path.cmp(&b.path));
    }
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
                if clean_index {
                    let _ = populate_indexed_dirsize_cache(&conn, &root_key, items, opts, cache);
                }
            },
        )?,
        timed_out: false,
        incomplete: false,
    })
}
