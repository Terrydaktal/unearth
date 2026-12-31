mod help;
pub(crate) use help::*;
mod arguments;
pub(crate) use arguments::*;
mod daemon;
pub(crate) use daemon::*;
#[cfg(all(test, unix))]
mod tests;

#[cfg(feature = "index")]
use super::index::{
    acquire_refresh_lock, print_watch_status, print_watch_status_json, purge_index_root,
    purge_index_root_path, rebuild_index_snapshot, rebuild_index_snapshot_path, refresh_index_root,
    refresh_index_root_path, run_indexed, run_recent_indexed, snapshot_cache_path,
    snapshot_lock_path, spawn_snapshot_refresh, stream_snapshot_cache, write_snapshot_cache,
};
use super::model::{ColorWhen, DirStatsCache, Options, SortField, SortOrder};
use super::patterns::contains_all_spec_from_opts;
use super::presentation::{default_color_spec, parse_ls_colors};
use super::search::{run_contains_all, run_full, run_standard};
#[cfg(feature = "watcher")]
use super::watcher;
use super::{SNAPSHOT_REFRESH_TIMEOUT, VERSION};
use std::env;
use std::ffi::{OsStr, OsString};
#[cfg(feature = "index")]
use std::fs;
use std::io::{self, BufWriter, IsTerminal, Write};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(not(feature = "watcher"))]
use std::process::Command;
use std::process::ExitCode;
use std::time::Duration;

fn is_broken_pipe_message(error: &str) -> bool {
    error.to_ascii_lowercase().contains("broken pipe")
}
fn apply_snapshot_refresh_timeout(opts: &mut Options) {
    if opts.snapshot_refresh && !opts.timeout_explicit {
        opts.timeout_dur = Some(SNAPSHOT_REFRESH_TIMEOUT);
    }
}

pub(crate) fn cli_main() -> ExitCode {
    if env::args_os().skip(1).any(|arg| arg == "--build-info") {
        fsx::build_info::print_json(crate::app_build_info(
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
        ));
        return ExitCode::SUCCESS;
    }
    let mut opts = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{}", e);
            }
            return ExitCode::from(2);
        }
    };
    apply_snapshot_refresh_timeout(&mut opts);
    #[cfg(feature = "index")]
    if let Some(root) = opts.index_refresh.as_deref() {
        let result = opts
            .index_refresh_os
            .as_deref()
            .map(std::path::Path::new)
            .map(|path| refresh_index_root_path(path, &opts))
            .unwrap_or_else(|| refresh_index_root(root, &opts));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::from(1)
            }
        };
    }
    #[cfg(feature = "index")]
    if let Some(root) = opts.index_snapshot.as_deref() {
        let result = opts
            .index_snapshot_os
            .as_deref()
            .map(std::path::Path::new)
            .map(rebuild_index_snapshot_path)
            .unwrap_or_else(|| rebuild_index_snapshot(root));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::from(1)
            }
        };
    }
    #[cfg(feature = "index")]
    if let Some(root) = opts.index_purge.as_deref() {
        let result = opts
            .index_purge_os
            .as_deref()
            .map(std::path::Path::new)
            .map(purge_index_root_path)
            .unwrap_or_else(|| purge_index_root(root));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::from(1)
            }
        };
    }
    #[cfg(feature = "index")]
    if opts.watch_status {
        let result = if opts.watch_status_json {
            print_watch_status_json()
        } else {
            print_watch_status()
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::from(1)
            }
        };
    }
    if opts.watch {
        return run_watch(&opts);
    }
    #[cfg(feature = "index")]
    let snapshot_path = if opts.snapshot_cache || opts.snapshot_refresh {
        snapshot_cache_path()
    } else {
        None
    };
    let content_spec = match contains_all_spec_from_opts(&opts) {
        Ok(v) => v,
        Err(e) => {
            if !e.trim().is_empty() {
                eprintln!("{}", e.trim());
            }
            return ExitCode::from(2);
        }
    };
    #[cfg(feature = "index")]
    if opts.snapshot_cache {
        if let Some(path) = snapshot_path.as_deref() {
            if path.is_file() {
                if let Err(e) = stream_snapshot_cache(path) {
                    if e.kind() == io::ErrorKind::BrokenPipe {
                        return ExitCode::SUCCESS;
                    }
                    eprintln!("unearth: failed to read snapshot cache: {}", e);
                    return ExitCode::from(1);
                }
                spawn_snapshot_refresh();
                return ExitCode::SUCCESS;
            }
        }
    }
    #[cfg(feature = "index")]
    let snapshot_lease = if let Some(path) = snapshot_path.as_deref() {
        let lock = snapshot_lock_path(path);
        let lease = lock
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| acquire_refresh_lock(&lock));
        match lease {
            Ok(file) => Some(file),
            Err(error) if opts.snapshot_refresh => {
                eprintln!("unearth: snapshot refresh unavailable: {error}");
                return ExitCode::from(1);
            }
            // Another cold reader may be filling the cache; still search live.
            Err(_) => None,
        }
    } else {
        None
    };
    let mut cache = DirStatsCache::default();
    let stdout_is_tty = io::stdout().is_terminal();
    let colors = if !super::presentation::style_enabled(&opts, stdout_is_tty) {
        default_color_spec()
    } else {
        parse_ls_colors()
    };
    #[cfg(feature = "index")]
    let implicit_watched_index = opts.force_full
        && !opts.index_mode
        && !opts.live_only
        && opts.recent_limit.is_none()
        && !opts.snapshot_cache
        && !opts.snapshot_refresh
        && content_spec.is_none();
    #[cfg(feature = "index")]
    let indexed = super::index::with_query_deadline(opts.timeout_dur, || {
        if opts.recent_limit.is_some() {
            run_recent_indexed(&opts, &mut cache, &colors).map(Some)
        } else if opts.index_mode || opts.index_if_watched || implicit_watched_index {
            run_indexed(
                &opts,
                content_spec.as_ref(),
                &mut cache,
                &colors,
                !opts.index_mode,
            )
        } else {
            Ok(None)
        }
    });
    #[cfg(not(feature = "index"))]
    let indexed = Ok(None);
    let result = match indexed {
        Ok(Some(result)) => Ok(result),
        Ok(None) => match content_spec {
            Some(spec) => run_contains_all(&opts, spec, &mut cache, &colors),
            None if opts.force_full => run_full(&opts, &mut cache, &colors),
            None => run_standard(&opts, &mut cache, &colors),
        },
        Err(error) => Err(error),
    };
    match result {
        Ok(mut run) => {
            // Never publish a snapshot containing silently partial recursive sizes.
            run.incomplete |= cache.incomplete;
            #[cfg(feature = "index")]
            if snapshot_lease.is_some() && !run.timed_out && !run.incomplete {
                if let Some(path) = snapshot_path.as_deref() {
                    if let Err(e) = write_snapshot_cache(path, &run.lines) {
                        eprintln!("unearth: failed to write snapshot cache: {}", e);
                    }
                }
            }
            #[cfg(feature = "index")]
            if opts.snapshot_refresh {
                return if run.timed_out || run.incomplete {
                    ExitCode::from(1)
                } else {
                    ExitCode::SUCCESS
                };
            }
            if !run.lines.is_empty() {
                let stdout = io::stdout();
                let mut lock = BufWriter::with_capacity(128 * 1024, stdout.lock());
                for line in run.lines {
                    if let Err(error) = lock
                        .write_all(line.as_bytes())
                        .and_then(|_| lock.write_all(b"\n"))
                    {
                        if error.kind() == io::ErrorKind::BrokenPipe {
                            return ExitCode::SUCCESS;
                        }
                        eprintln!("unearth: failed to write output: {error}");
                        return ExitCode::from(1);
                    }
                }
                if let Err(error) = lock.flush() {
                    if error.kind() == io::ErrorKind::BrokenPipe {
                        return ExitCode::SUCCESS;
                    }
                    eprintln!("unearth: failed to flush output: {error}");
                    return ExitCode::from(1);
                }
            }
            if run.timed_out {
                eprintln!("unearth: search timed out; results are incomplete");
                ExitCode::from(1)
            } else if run.incomplete {
                eprintln!("unearth: search could not read every entry; results are incomplete");
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            if is_broken_pipe_message(&e) {
                return ExitCode::SUCCESS;
            }
            if !e.trim().is_empty() {
                eprintln!("{}", e.trim());
            }
            ExitCode::from(1)
        }
    }
}
