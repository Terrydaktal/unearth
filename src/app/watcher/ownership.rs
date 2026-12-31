use super::*;

#[derive(Clone, Debug)]
pub(super) struct WatcherOwner {
    pub(super) pid: i64,
    pub(super) boot_id: String,
    pub(super) starttime: i64,
}

type ExistingOwner = (Option<i64>, Option<String>, Option<i64>, Option<String>);

use fsx::process::{watch_status, Owner};

pub(super) fn current_owner() -> &'static WatcherOwner {
    static OWNER: OnceLock<WatcherOwner> = OnceLock::new();
    OWNER.get_or_init(|| {
        let pid = std::process::id();
        WatcherOwner {
            pid: i64::from(pid),
            boot_id: fsx::process::boot_id().unwrap_or_default(),
            starttime: process_starttime(i64::from(pid)).unwrap_or_default(),
        }
    })
}

pub(super) fn require_owner(changed: usize) -> Result<(), String> {
    if changed == 1 {
        Ok(())
    } else {
        Err("watcher lost ownership; refusing stale state update".into())
    }
}

pub(super) fn process_starttime(pid: i64) -> Option<i64> {
    fsx::process::starttime(u32::try_from(pid).ok()?).and_then(|t| i64::try_from(t).ok())
}

pub(super) fn owner_is_alive(pid: Option<i64>, boot: Option<&str>, start: Option<i64>) -> bool {
    watch_status(pid, boot, start) == Owner::Alive
}

/// Bind the restart to the process instance, not a numeric PID which can
/// be recycled between reading watch_state and delivering SIGTERM.
#[cfg(target_os = "linux")]
fn terminate_matching_owner(pid: i64, boot: &str, start: i64) -> Result<(), String> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let pid = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or("invalid watcher PID")?;
    let checked = |err: io::Error| {
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(format!("cannot stop watcher {pid} safely: {err}"))
        }
    };
    // SAFETY: pidfd_open returns a new owned descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return checked(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was freshly returned by pidfd_open.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    match watch_status(Some(i64::from(pid)), Some(boot), Some(start)) {
        Owner::Gone => return Ok(()),
        Owner::Unknown => return Err(format!("cannot confirm owner of watcher {pid}")),
        Owner::Alive => {}
    }
    // SAFETY: the descriptor pins the checked owner and we pass no siginfo.
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    } < 0
    {
        return checked(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn terminate_matching_owner(pid: i64, _: &str, _: i64) -> Result<(), String> {
    Err(format!(
        "stop existing watcher {pid} explicitly before restarting"
    ))
}

fn stop_existing_watchers(roots: &[RootState]) -> Result<(), String> {
    let conn = open_index_db_writer()?;
    let current = current_owner();
    let mut owners = Vec::new();
    for root in roots {
        let existing: Option<ExistingOwner> = conn
            .query_row(
                "SELECT watcher_pid, owner_boot_id, owner_starttime, status
                 FROM watch_state WHERE root=?1",
                [&root.key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((Some(pid), Some(boot_id), Some(starttime), status)) = existing else {
            continue;
        };
        let same_owner =
            pid == current.pid && boot_id == current.boot_id && starttime == current.starttime;
        if same_owner
            || !matches!(
                status.as_deref(),
                Some("starting" | "running" | "recovering")
            )
            || !owner_is_alive(Some(pid), Some(&boot_id), Some(starttime))
        {
            continue;
        }
        if !owners
            .iter()
            .any(|(existing_pid, existing_boot, existing_start)| {
                *existing_pid == pid && existing_boot == &boot_id && *existing_start == starttime
            })
        {
            owners.push((pid, boot_id, starttime));
        }
    }
    for (pid, boot_id, starttime) in &owners {
        let mut stmt = conn
            .prepare(
                "SELECT root FROM watch_state
                 WHERE watcher_pid=?1 AND owner_boot_id=?2 AND owner_starttime=?3
                   AND status IN ('starting', 'running', 'recovering')",
            )
            .map_err(|e| e.to_string())?;
        let owned_roots = stmt
            .query_map(params![pid, boot_id, starttime], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        if owned_roots
            .iter()
            .any(|owned| !roots.iter().any(|root| &root.key == owned))
        {
            return Err(format!(
                "watcher pid {pid} owns additional roots; stop it explicitly before restarting"
            ));
        }
    }
    drop(conn);

    for (pid, boot_id, starttime) in &owners {
        eprintln!(
            "unearth: stopping existing watcher pid {} before restarting its root",
            pid
        );
        terminate_matching_owner(*pid, boot_id, *starttime)?;
        let deadline = Instant::now() + WATCH_RESTART_TIMEOUT;
        while owner_is_alive(Some(*pid), Some(boot_id), Some(*starttime)) {
            if Instant::now() >= deadline {
                return Err(format!(
                    "existing watcher pid {} did not stop within {} seconds",
                    pid,
                    WATCH_RESTART_TIMEOUT.as_secs()
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

pub(super) fn claim_watch_states(roots: &[RootState]) -> Result<(), String> {
    let owner = current_owner();
    if !owner_is_alive(Some(owner.pid), Some(&owner.boot_id), Some(owner.starttime)) {
        return Err("cannot verify this watcher's boot and process identity".into());
    }
    stop_existing_watchers(roots)?;
    let conn = open_index_db_writer()?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    for root in roots {
        let existing: Option<ExistingOwner> = tx
            .query_row(
                "SELECT watcher_pid, owner_boot_id, owner_starttime, status
                 FROM watch_state WHERE root=?1",
                [&root.key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((pid, boot_id, starttime, status)) = existing {
            let same_owner = pid == Some(owner.pid)
                && boot_id.as_deref() == Some(owner.boot_id.as_str())
                && starttime == Some(owner.starttime);
            if !same_owner
                && matches!(
                    status.as_deref(),
                    Some("starting" | "running" | "recovering")
                )
                && watch_status(pid, boot_id.as_deref(), starttime) != Owner::Gone
            {
                return Err(format!(
                    "a live watcher already owns {} (pid {})",
                    root.key,
                    pid.unwrap_or_default()
                ));
            }
        }
        tx.execute(
            "INSERT INTO watch_state(root, backend, status, generation, dirty, online,
                                     watcher_pid, error, owner_boot_id, owner_starttime, heartbeat)
             VALUES (?1, 'starting', 'starting', 0, 1, 1, ?2, NULL, ?3, ?4, ?5)
             ON CONFLICT(root) DO UPDATE SET backend='starting', status='starting', dirty=1,
                 online=1, watcher_pid=excluded.watcher_pid, error=NULL,
                 owner_boot_id=excluded.owner_boot_id, owner_starttime=excluded.owner_starttime,
                 heartbeat=excluded.heartbeat",
            params![
                root.key,
                owner.pid,
                owner.boot_id,
                owner.starttime,
                now_seconds()
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    for root in roots {
        record_watch_event(&root.key, "claim", "watcher claimed root");
        update_watch_task(&root.key, "watcher", "starting", None);
    }
    Ok(())
}

pub(super) fn heartbeat_states(
    conn: &mut Connection,
    roots: &[RootState],
    backend: &str,
    owner: &WatcherOwner,
    caches: &mut DbCaches,
) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    maintenance::sweep(&tx, caches)?;
    for root in roots {
        require_owner(
            tx.execute(
                "UPDATE watch_state SET backend=?2, heartbeat=?3, watcher_pid=?4,
                 status=CASE WHEN dirty=0 THEN 'running' ELSE status END,
                 online=1, error=CASE WHEN dirty=0 THEN NULL ELSE error END
             WHERE root=?1 AND watcher_pid=?4 AND owner_boot_id=?5 AND owner_starttime=?6",
                params![
                    root.key,
                    backend,
                    now_seconds(),
                    owner.pid,
                    owner.boot_id,
                    owner.starttime
                ],
            )
            .map_err(|e| e.to_string())?,
        )?;
    }
    tx.commit().map_err(|e| e.to_string())
}

fn shutdown_states(roots: &[RootState]) {
    let owner = current_owner();
    if let Ok(conn) = open_index_db_writer() {
        for root in roots {
            let changed = conn.execute(
                "UPDATE watch_state SET status='stopped', online=0, dirty=0
                 WHERE root=?1 AND owner_boot_id=?2 AND owner_starttime=?3 AND watcher_pid=?4",
                params![root.key, owner.boot_id, owner.starttime, owner.pid],
            );
            if !matches!(changed, Ok(1)) {
                continue;
            }
            record_watch_event(&root.key, "shutdown", "watcher stopped");
            update_watch_task(&root.key, "watcher", "stopped", None);
            update_watch_task(&root.key, "database", "stopped", None);
            update_watch_task(&root.key, "query-server", "stopped", None);
            update_watch_task(&root.key, "metrics", "stopped", None);
        }
    }
}

pub(super) struct WatchStateGuard {
    pub(super) roots: Vec<RootState>,
}

impl Drop for WatchStateGuard {
    fn drop(&mut self) {
        shutdown_states(&self.roots);
    }
}

pub(super) fn update_states(
    roots: &[RootState],
    backend: &str,
    status: &str,
    dirty: bool,
    online: bool,
    error: Option<&str>,
    reconcile: bool,
) -> Result<(), String> {
    let owner = current_owner();
    let conn = open_index_db_writer()?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let now = now_seconds();
    for root in roots {
        require_owner(
            tx.execute(
                "UPDATE watch_state SET backend=?2, status=?3,
                last_reconcile=CASE WHEN ?9 THEN ?4 ELSE last_reconcile END,
                dirty=?5, online=?6, error=?8, heartbeat=?12
             WHERE root=?1 AND watcher_pid=?7 AND owner_boot_id=?10 AND owner_starttime=?11",
                params![
                    root.key,
                    backend,
                    status,
                    if reconcile { Some(now) } else { None },
                    i64::from(dirty),
                    i64::from(online),
                    std::process::id() as i64,
                    error,
                    reconcile,
                    owner.boot_id,
                    owner.starttime,
                    now,
                ],
            )
            .map_err(|e| e.to_string())?,
        )?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    for root in roots {
        let detail = error.unwrap_or(status);
        record_watch_event(&root.key, "state", detail);
        update_watch_task(&root.key, "watcher", status, error);
    }
    Ok(())
}

pub(super) fn update_state_error(root: &str, backend: &str, error: &str) -> Result<(), String> {
    let owner = current_owner();
    let conn = open_index_db_writer()?;
    require_owner(
        conn.execute(
            "UPDATE watch_state SET backend=?2, status='error', dirty=1, online=0,
             error=?4, heartbeat=?7
         WHERE root=?1 AND watcher_pid=?3 AND owner_boot_id=?5 AND owner_starttime=?6",
            params![
                root,
                backend,
                owner.pid,
                error,
                owner.boot_id,
                owner.starttime,
                now_seconds()
            ],
        )
        .map_err(|e| e.to_string())?,
    )?;
    record_watch_event(root, "error", error);
    update_watch_task(root, "watcher", "error", Some(error));
    Ok(())
}

pub(super) fn mark_reconciled(root: &str, backend: &str) -> Result<(), String> {
    mark_reconciled_status(root, backend, "running")
}

pub(super) fn mark_initial_reconciled(root: &str, backend: &str) -> Result<(), String> {
    mark_reconciled_status(root, backend, "starting")
}

fn mark_reconciled_status(root: &str, backend: &str, status: &str) -> Result<(), String> {
    let owner = current_owner();
    let mut conn = open_index_db_writer()?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    maintenance::rebuild_checks(&tx, root).map_err(|e| e.to_string())?;
    require_owner(
        tx.execute(
            "UPDATE watch_state SET backend=?2, status=?3, generation=generation+1,
              last_reconcile=?4, dirty=0, online=1, error=NULL, heartbeat=?4
         WHERE root=?1 AND watcher_pid=?5 AND owner_boot_id=?6 AND owner_starttime=?7",
            params![
                root,
                backend,
                status,
                now_seconds(),
                owner.pid,
                owner.boot_id,
                owner.starttime
            ],
        )
        .map_err(|e| e.to_string())?,
    )?;
    tx.commit().map_err(|e| e.to_string())?;
    record_watch_event(root, "reconcile", "root reconciled");
    update_watch_task(root, "watcher", status, None);
    Ok(())
}
