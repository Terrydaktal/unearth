mod metrics;
use metrics::*;
mod caches;
use caches::*;
mod queue;
use queue::*;
mod ownership;
use ownership::*;
mod batch;
use batch::*;
mod mutations;
use mutations::*;
mod inotify;
use inotify::*;
mod fanotify;
use fanotify::*;
mod mounts;
use mounts::*;
#[cfg(test)]
mod tests;

use super::*;
use crossbeam_channel::{bounded, Receiver, Sender};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "watch_maintenance.rs"]
mod maintenance;
#[path = "watcher_policy.rs"]
mod watcher_policy;
use watcher_policy::periodic_reconcile_interval;
#[cfg(test)]
use watcher_policy::periodic_reconcile_interval_from;

const EVENT_CREATE: i64 = 1;
const EVENT_MODIFY: i64 = 2;
const EVENT_DELETE: i64 = 3;
const EVENT_MOVE: i64 = 4;
const EVENT_ATTRIB: i64 = 5;
const EVENT_RECONCILE: i64 = 6;
const EVENT_OVERFLOW: i64 = 7;

const ACTOR_UNKNOWN: &str = "unknown";
const ACTOR_RECONCILE: &str = "unearth:reconcile";
const WATCH_BATCH_MAX: usize = 4096;
const WATCH_CHANNEL_CAPACITY: usize = 16_384;
const WATCH_BATCH_DELAY: Duration = Duration::from_millis(125);
const WATCH_BACKEND_WAIT: Duration = Duration::from_millis(500);
const WATCH_MOUNT_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const WATCH_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const MAX_STARTUP_REPLAY_BATCHES: usize = 1024;
const PENDING_MOVE_TIMEOUT: Duration = Duration::from_secs(2);
const WATCH_RESTART_TIMEOUT: Duration = Duration::from_secs(10);
const LIVE_ID_CACHE_CAPACITY: usize = 32_768;

#[cfg(unix)]
static WATCH_STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_watch_signal(_signal: libc::c_int) {
    WATCH_STOP.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
fn install_watch_signal_handlers() {
    unsafe {
        let handler = handle_watch_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

#[derive(Clone, Debug)]
struct Actor {
    executable: String,
    classification: String,
    uid: Option<i64>,
    pid: Option<i64>,
}

impl Actor {
    fn unknown() -> Self {
        Self {
            executable: ACTOR_UNKNOWN.to_string(),
            classification: ACTOR_UNKNOWN.to_string(),
            uid: None,
            pid: None,
        }
    }

    fn reconcile() -> Self {
        Self {
            executable: ACTOR_RECONCILE.to_string(),
            classification: "reconcile".to_string(),
            uid: None,
            pid: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Upsert,
    Remove,
    Move,
    Reconcile,
    Overflow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IndexedPathState {
    Missing,
    NonDirectory,
    Directory,
}

#[cfg(target_os = "linux")]
mod link_guards;
mod snapshot_budget;
use snapshot_budget::{SnapshotBudget, SnapshotLease};

const WATCH_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const WATCH_QUEUED_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

struct ReconcileScan {
    entries: Arc<Vec<ScannedIndexEntry>>,
    _lease: Option<Arc<SnapshotLease>>,
}

#[derive(Clone, Debug)]
struct FsEvent {
    action: Action,
    path: PathBuf,
    old_path: Option<PathBuf>,
    is_dir: bool,
    actor: Actor,
    event_kind: i64,
    at: i64,
    scanned_entries: Option<Arc<Vec<ScannedIndexEntry>>>,
    snapshot_lease: Option<Arc<SnapshotLease>>,
}

#[derive(Clone, Debug)]
struct RootState {
    key: String,
    path: PathBuf,
}

type InitialScans = HashMap<String, Vec<ScannedIndexEntry>>;
type StartedBackend = (EventReceiver, String, Option<String>, InitialScans);

pub(crate) fn run(opts: &Options) -> Result<(), String> {
    if opts.positional.is_empty() {
        return Err("--watch requires at least one directory root".to_string());
    }
    let _ = initialize_index_db()?;
    let mut roots = Vec::new();
    for (index, raw) in opts.positional.iter().enumerate() {
        let raw_path = (opts.positional_os.len() == opts.positional.len())
            .then(|| PathBuf::from(&opts.positional_os[index]));
        let path =
            fs::canonicalize(raw_path.unwrap_or_else(|| PathBuf::from(expand_home_path(raw))))
                .map_err(|e| format!("cannot watch '{}': {}", raw, e))?;
        if !path.is_dir() {
            return Err(format!("--watch target '{}' is not a directory", raw));
        }
        let key = normalize_index_dir(&path);
        if !roots.iter().any(|root: &RootState| root.key == key) {
            roots.push(RootState { key, path });
        }
    }
    if roots.is_empty() {
        return Err("--watch did not receive a usable directory root".to_string());
    }
    // Overlapping roots make one event belong to multiple ownership domains
    // and cause duplicate subtree scans. Require callers to watch the common
    // ancestor once instead.
    let mut paths: Vec<&Path> = roots.iter().map(|root| root.path.as_path()).collect();
    // Path ordering groups descendants by component, even with siblings like a-.
    paths.sort_unstable();
    for pair in paths.windows(2) {
        if pair[1].starts_with(pair[0]) {
            return Err(format!(
                "watch roots overlap: '{}' contains '{}'",
                pair[0].display(),
                pair[1].display()
            ));
        }
    }

    #[cfg(unix)]
    {
        WATCH_STOP.store(false, Ordering::Relaxed);
        install_watch_signal_handlers();
    }

    claim_watch_states(&roots)?;
    for root in &roots {
        record_watch_config(&root.key, opts);
    }
    let _watch_state_guard = WatchStateGuard {
        roots: roots.clone(),
    };
    let _query_server = start_query_server()?;
    for root in &roots {
        update_watch_task(&root.key, "query-server", "running", None);
        update_watch_task(&root.key, "database", "starting", None);
    }
    let mut metrics_counters = None;
    let diagnostics_disabled = std::env::var("FSX_DIAGNOSTICS")
        .map(|value| matches!(value.as_str(), "0" | "off" | "false"))
        .unwrap_or(false);
    let _metrics_logger = if !diagnostics_disabled {
        if let Some(path) = opts
            .watch_metrics_os
            .as_deref()
            .map(Path::new)
            .or_else(|| opts.watch_metrics.as_deref().map(Path::new))
        {
            let counters = Arc::new(MetricsCounters::default());
            let logger = match MetricsLogger::start(
                path,
                Arc::clone(&counters),
                Duration::from_secs(opts.watch_metrics_ttl.max(1)),
                opts.watch_metrics_max_bytes,
            ) {
                Ok(logger) => logger,
                Err(error) => {
                    return Err(error);
                }
            };
            metrics_counters = Some(counters);
            for root in &roots {
                update_watch_task(&root.key, "metrics", "running", None);
            }
            Some(logger)
        } else {
            None
        }
    } else {
        eprintln!("unearth: optional diagnostics disabled by FSX_DIAGNOSTICS");
        None
    };
    let (events, backend, backend_error, mut initial_scans) = match start_backend(&roots, opts) {
        Ok(result) => result,
        Err(error) => {
            for root in &roots {
                let _ = update_state_error(&root.key, "none", &error);
            }
            return Err(error);
        }
    };
    if let Some(error) = backend_error {
        eprintln!("unearth: fanotify unavailable, using inotify: {}", error);
    }
    update_states(&roots, &backend, "starting", false, true, None, false)?;
    let mut event_conn = open_index_db_writer()?;
    maintenance::install(&event_conn)?;
    for root in &roots {
        update_watch_task(&root.key, "database", "running", None);
    }
    let owner = current_owner();
    let mut db_caches = DbCaches::default();

    {
        let tx = event_conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        maintenance::sweep(&tx, &mut db_caches)?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    let mut initial_error = None;
    for root in &roots {
        if WATCH_STOP.load(Ordering::Relaxed) {
            return Err("watcher interrupted during initial index scan".to_string());
        }
        let started = Instant::now();
        let result = if let Some(entries) = initial_scans.remove(&root.key) {
            if WATCH_STOP.load(Ordering::Relaxed) {
                Err("watcher interrupted during initial index scan".to_string())
            } else {
                refresh_index_root_from_scan(&root.key, entries)
            }
        } else {
            refresh_index_root_cancellable(&root.key, opts, Some(&WATCH_STOP))
        };
        metric_add(
            metrics_counters
                .as_deref()
                .map(|metrics| &metrics.refreshes),
            1,
        );
        metric_elapsed(
            metrics_counters
                .as_deref()
                .map(|metrics| &metrics.refresh_nanos),
            started,
        );
        if let Err(error) = result {
            initial_error = Some(format!("{}: {}", root.key, error));
            update_state_error(&root.key, &backend, &error)?;
        } else {
            mark_initial_reconciled(&root.key, &backend)?;
        }
    }
    if let Some(error) = initial_error {
        return Err(format!("initial live index scan failed: {}", error));
    }
    if WATCH_STOP.load(Ordering::Relaxed) {
        return Err("watcher interrupted during initial index scan".to_string());
    }
    let mut replay_batches = 0usize;
    while let Ok(first) = events.recv_timeout(Duration::from_millis(10)) {
        replay_batches = replay_batches.saturating_add(1);
        let mut startup_events = vec![first];
        while startup_events.len() < WATCH_BATCH_MAX {
            match events.try_recv() {
                Ok(event) => startup_events.push(event),
                Err(crossbeam_channel::TryRecvError::Empty)
                | Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            }
        }
        metric_max(
            metrics_counters
                .as_deref()
                .map(|metrics| &metrics.queue_high_water),
            events.len() as u64,
        );
        metric_max(
            metrics_counters
                .as_deref()
                .map(|metrics| &metrics.batch_high_water),
            startup_events.len() as u64,
        );
        if let Err(error) = process_batch_reliably(
            &roots,
            &backend,
            opts,
            startup_events,
            &mut event_conn,
            &mut db_caches,
            metrics_counters.as_deref(),
        ) {
            for root in &roots {
                let _ = update_state_error(&root.key, &backend, &error);
            }
            return Err(format!("initial live event replay failed: {error}"));
        }
        if replay_batches >= MAX_STARTUP_REPLAY_BATCHES {
            eprintln!(
                "unearth: startup event replay reached its bound; continuing with live processing"
            );
            break;
        }
    }
    if WATCH_STOP.load(Ordering::Relaxed) {
        return Err("watcher interrupted during initial event replay".to_string());
    }
    drop(initial_scans);
    purge_unused_allocator_pages();
    update_states(&roots, &backend, "running", false, true, None, false)?;
    eprintln!(
        "unearth: live index watching {} root{} with {}",
        roots.len(),
        if roots.len() == 1 { "" } else { "s" },
        backend
    );

    let mut last_heartbeat = std::time::Instant::now();
    let reconcile_interval = periodic_reconcile_interval();
    let mut last_periodic_reconcile = std::time::Instant::now();
    if reconcile_interval.is_none() {
        eprintln!("unearth: periodic reconciliation disabled; recovery scans remain event-driven");
    }
    loop {
        #[cfg(unix)]
        if WATCH_STOP.load(Ordering::Relaxed) {
            break;
        }
        if last_heartbeat.elapsed() >= WATCH_HEARTBEAT_INTERVAL {
            heartbeat_states(&mut event_conn, &roots, &backend, owner, &mut db_caches)?;
            last_heartbeat = std::time::Instant::now();
        }
        if reconcile_interval.is_some_and(|interval| last_periodic_reconcile.elapsed() >= interval)
        {
            for root in &roots {
                let started = Instant::now();
                let result = reconcile_subtree(&mut event_conn, &root.path, opts, &mut db_caches);
                metric_add(
                    metrics_counters
                        .as_deref()
                        .map(|metrics| &metrics.subtree_scans),
                    1,
                );
                metric_elapsed(
                    metrics_counters
                        .as_deref()
                        .map(|metrics| &metrics.subtree_scan_nanos),
                    started,
                );
                if let Err(error) = result {
                    eprintln!(
                        "unearth: periodic reconciliation of {} failed: {error}",
                        root.key
                    );
                    let _ = update_state_error(&root.key, &backend, &error);
                } else {
                    let _ = mark_reconciled(&root.key, &backend);
                }
            }
            last_periodic_reconcile = std::time::Instant::now();
        }
        let first = match events.recv_timeout(Duration::from_millis(500)) {
            Ok(event) => event,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                let error = "live watcher backend stopped".to_string();
                for root in &roots {
                    let _ = update_state_error(&root.key, &backend, &error);
                }
                return Err(error);
            }
        };
        let mut batch = vec![first];
        let deadline = std::time::Instant::now() + WATCH_BATCH_DELAY;
        while batch.len() < WATCH_BATCH_MAX {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match events.recv_timeout(remaining) {
                Ok(event) => batch.push(event),
                Err(crossbeam_channel::RecvTimeoutError::Timeout)
                | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }
        metric_max(
            metrics_counters
                .as_deref()
                .map(|metrics| &metrics.queue_high_water),
            events.len() as u64,
        );
        metric_max(
            metrics_counters
                .as_deref()
                .map(|metrics| &metrics.batch_high_water),
            batch.len() as u64,
        );
        if let Err(error) = process_batch_reliably(
            &roots,
            &backend,
            opts,
            batch,
            &mut event_conn,
            &mut db_caches,
            metrics_counters.as_deref(),
        ) {
            eprintln!("unearth: live event recovery failed: {error}; stopping watcher");
            for root in &roots {
                let _ = update_state_error(&root.key, &backend, &error);
            }
            return Err(error);
        }
    }
    Ok(())
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn matching_root<'a>(roots: &'a [RootState], path: &Path) -> Option<&'a RootState> {
    // Startup rejects overlapping roots. Use native components, not an
    // encoded database key and a newly allocated prefix for each root.
    roots.iter().find(|root| path.starts_with(&root.path))
}

fn start_backend(roots: &[RootState], opts: &Options) -> Result<StartedBackend, String> {
    match start_fanotify(roots) {
        Ok((rx, name)) => Ok((rx, name, None, HashMap::new())),
        Err(fanotify_error) => {
            let (rx, scans) = start_inotify(roots, opts)?;
            Ok((rx, "inotify".to_string(), Some(fanotify_error), scans))
        }
    }
}

fn event(action: Action, path: PathBuf, is_dir: bool, _backend: &str, actor: Actor) -> FsEvent {
    FsEvent {
        action,
        path,
        old_path: None,
        is_dir,
        actor,
        event_kind: match action {
            Action::Upsert => EVENT_CREATE,
            Action::Remove => EVENT_DELETE,
            Action::Move => EVENT_MOVE,
            Action::Reconcile => EVENT_RECONCILE,
            Action::Overflow => EVENT_OVERFLOW,
        },
        at: now_nanos(),
        scanned_entries: None,
        snapshot_lease: None,
    }
}

fn classify_actor(pid: i32) -> Actor {
    if pid <= 0 {
        return Actor::unknown();
    }
    static ACTOR_CACHE: OnceLock<Mutex<HashMap<(i32, i64), Actor>>> = OnceLock::new();
    let starttime = process_starttime(i64::from(pid)).unwrap_or_default();
    if starttime != 0 {
        if let Ok(cache) = ACTOR_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            if let Some(actor) = cache.get(&(pid, starttime)) {
                return actor.clone();
            }
        }
    }
    let proc_root = PathBuf::from(format!("/proc/{pid}"));
    let executable = fs::read_link(proc_root.join("exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("pid:{pid}"));
    let uid = fs::read_to_string(proc_root.join("status"))
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?.split_whitespace().next()?;
                rest.parse::<i64>().ok()
            })
        });
    let lower = executable.to_ascii_lowercase();
    let classification = if lower.contains("codex") {
        "codex"
    } else if uid == Some(0)
        || lower.contains("systemd")
        || lower.contains("packagekit")
        || lower.contains("pacman")
        || lower.contains("dnf")
        || lower.contains("apt")
    {
        "system"
    } else if [
        "/bash", "/zsh", "/fish", "/vim", "/nvim", "/micro", "/nano", "/kate", "/emacs", "/helix",
        "/hx", "/code",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
    {
        "manual"
    } else {
        "application"
    };
    let actor = Actor {
        executable,
        classification: classification.to_string(),
        uid,
        pid: Some(i64::from(pid)),
    };
    if starttime != 0 {
        if let Ok(mut cache) = ACTOR_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            cache.insert((pid, starttime), actor.clone());
            if cache.len() > 4096 {
                cache.retain(|(cached_pid, cached_start), _| {
                    process_starttime(i64::from(*cached_pid)) == Some(*cached_start)
                });
            }
        }
    }
    actor
}

fn panic_text(payload: &Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}

#[cfg(target_os = "linux")]
fn transient_watch_path_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT) | Some(libc::ENOTDIR)
    )
}
