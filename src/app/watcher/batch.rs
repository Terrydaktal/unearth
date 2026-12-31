use super::*;

pub(super) fn process_batch_reliably(
    roots: &[RootState],
    backend: &str,
    opts: &Options,
    batch: Vec<FsEvent>,
    conn: &mut Connection,
    db_caches: &mut DbCaches,
    metrics: Option<&MetricsCounters>,
) -> Result<(), String> {
    let global_overflow = batch
        .iter()
        .any(|event| event.action == Action::Overflow && event.path == Path::new("/"));
    let affected_roots = roots
        .iter()
        .filter(|root| {
            global_overflow
                || batch.iter().any(|event| {
                    event.path.starts_with(&root.path)
                        || event
                            .old_path
                            .as_deref()
                            .is_some_and(|path| path.starts_with(&root.path))
                })
        })
        .cloned()
        .collect::<Vec<_>>();
    if global_overflow {
        for root in &affected_roots {
            record_watch_event(
                &root.key,
                "overflow",
                "watch queue overflow; reconciliation required",
            );
        }
    }
    match process_batch(roots, backend, opts, batch, conn, db_caches, metrics) {
        Ok(()) => Ok(()),
        Err(batch_error) => {
            // A complete scan is the source of truth after any partial commit,
            // database error, unresolved event, or failed subtree reconciliation.
            let mut recovery_errors = Vec::new();
            for root in &affected_roots {
                let _ = update_state_error(&root.key, backend, &batch_error);
                db_caches.clear();
                let started = Instant::now();
                let result = refresh_index_root_cancellable(&root.key, opts, Some(&WATCH_STOP));
                metric_add(metrics.map(|metrics| &metrics.refreshes), 1);
                metric_elapsed(metrics.map(|metrics| &metrics.refresh_nanos), started);
                db_caches.clear();
                match result {
                    Ok(()) => {
                        record_watch_event(&root.key, "recovery", "full reconciliation completed");
                        if let Err(error) = mark_reconciled(&root.key, backend) {
                            recovery_errors.push(format!("{}: {error}", root.key));
                        }
                    }
                    Err(error) => {
                        record_watch_event(&root.key, "recovery-error", &error);
                        let _ = update_state_error(&root.key, backend, &error);
                        recovery_errors.push(format!("{}: {error}", root.key));
                    }
                }
            }
            if recovery_errors.is_empty() {
                eprintln!(
                    "unearth: recovered failed live event batch with a full index refresh: {batch_error}"
                );
                Ok(())
            } else {
                Err(format!(
                    "{batch_error}; full recovery failed for {}",
                    recovery_errors.join("; ")
                ))
            }
        }
    }
}

fn process_batch(
    roots: &[RootState],
    backend: &str,
    opts: &Options,
    batch: Vec<FsEvent>,
    conn: &mut Connection,
    db_caches: &mut DbCaches,
    metrics: Option<&MetricsCounters>,
) -> Result<(), String> {
    metric_max(
        metrics.map(|metrics| &metrics.batch_high_water),
        batch.len() as u64,
    );
    metric_add(
        metrics.map(|metrics| &metrics.raw_events),
        batch.len() as u64,
    );
    let batch = coalesce_batch(batch);
    metric_add(
        metrics.map(|metrics| &metrics.coalesced_events),
        batch.len() as u64,
    );
    metric_add(metrics.map(|metrics| &metrics.batches), 1);
    let mut full_refresh = HashSet::<String>::new();
    let mut reconcile = HashSet::<PathBuf>::new();
    let mut reconcile_scans = HashMap::<PathBuf, ReconcileScan>::new();
    let mut recovery_roots = HashSet::<String>::new();
    let mut touched_roots = HashMap::<String, i64>::new();
    let mut touched_parents = HashSet::<PathBuf>::new();
    let db_started = Instant::now();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    db_caches.validate(&tx)?;
    let now = now_seconds();
    for event in &batch {
        let new_root = matching_root(roots, &event.path);
        let old_root = event
            .old_path
            .as_deref()
            .and_then(|path| matching_root(roots, path));
        if new_root.is_none() && old_root.is_none() && event.action == Action::Overflow {
            for root in roots {
                full_refresh.insert(root.key.clone());
                recovery_roots.insert(root.key.clone());
                begin_recovery(&tx, &root.key, now)?;
                record_state_touch(&mut touched_roots, &root.key, event.at);
            }
            continue;
        }
        if event.action == Action::Move {
            metric_add(metrics.map(|metrics| &metrics.moves), 1);
            let mut changed_roots = HashSet::new();
            let old_key = event.old_path.as_deref().map(normalize_index_dir);
            let new_key = normalize_index_dir(&event.path);
            let old_is_indexed = old_root
                .zip(old_key.as_deref())
                .is_some_and(|(root, path)| !is_root_index_excluded_path(&root.key, path));
            let new_is_indexed =
                new_root.is_some_and(|root| !is_root_index_excluded_path(&root.key, &new_key));
            if event.is_dir
                && old_is_indexed
                && new_is_indexed
                && move_indexed_directory(
                    &tx,
                    event.old_path.as_deref().unwrap(),
                    &event.path,
                    &event.actor,
                    event.event_kind,
                    db_caches,
                )?
            {
                for (root, path) in [
                    (old_root.unwrap(), event.old_path.as_deref().unwrap()),
                    (new_root.unwrap(), event.path.as_path()),
                ] {
                    upsert_parent_directory_once(
                        &tx,
                        root,
                        path,
                        &event.actor,
                        event.event_kind,
                        db_caches,
                        &mut touched_parents,
                    )?;
                    changed_roots.insert(root.key.clone());
                }
                for root in changed_roots {
                    record_state_touch(&mut touched_roots, &root, event.at);
                }
                continue;
            }
            if let (Some(old_path), Some(root)) = (event.old_path.as_deref(), old_root) {
                if old_is_indexed {
                    remove_path(&tx, old_path, event.is_dir, db_caches)?;
                    upsert_parent_directory_once(
                        &tx,
                        root,
                        old_path,
                        &event.actor,
                        event.event_kind,
                        db_caches,
                        &mut touched_parents,
                    )?;
                    changed_roots.insert(root.key.clone());
                }
            }
            if let Some(root) = new_root {
                if new_is_indexed {
                    let state = upsert_path(
                        &tx,
                        &event.path,
                        event.is_dir,
                        &event.actor,
                        event.event_kind,
                        db_caches,
                    )?;
                    if state == IndexedPathState::Directory {
                        reconcile.insert(event.path.clone());
                        if let Some(entries) = event.scanned_entries.as_ref() {
                            reconcile_scans.insert(
                                event.path.clone(),
                                ReconcileScan {
                                    entries: Arc::clone(entries),
                                    _lease: event.snapshot_lease.clone(),
                                },
                            );
                        }
                    }
                    upsert_parent_directory_once(
                        &tx,
                        root,
                        &event.path,
                        &event.actor,
                        event.event_kind,
                        db_caches,
                        &mut touched_parents,
                    )?;
                    changed_roots.insert(root.key.clone());
                }
            }
            for root in changed_roots {
                record_state_touch(&mut touched_roots, &root, event.at);
            }
            continue;
        }
        let Some(root) = new_root else {
            continue;
        };
        if is_root_index_excluded_path(&root.key, &normalize_index_dir(&event.path)) {
            continue;
        }
        match event.action {
            Action::Overflow => {
                metric_add(metrics.map(|metrics| &metrics.overflows), 1);
                recovery_roots.insert(root.key.clone());
                if event.path != Path::new("/") && event.path != root.path {
                    if fs::symlink_metadata(&event.path).is_ok() {
                        match upsert_path(
                            &tx,
                            &event.path,
                            event.is_dir,
                            &event.actor,
                            EVENT_RECONCILE,
                            db_caches,
                        )? {
                            IndexedPathState::Directory => {
                                reconcile.insert(event.path.clone());
                            }
                            IndexedPathState::Missing | IndexedPathState::NonDirectory => {}
                        }
                    }
                    upsert_parent_directory_once(
                        &tx,
                        root,
                        &event.path,
                        &event.actor,
                        EVENT_RECONCILE,
                        db_caches,
                        &mut touched_parents,
                    )?;
                } else {
                    full_refresh.insert(root.key.clone());
                }
                begin_recovery(&tx, &root.key, now)?;
                record_state_touch(&mut touched_roots, &root.key, event.at);
            }
            Action::Reconcile => {
                metric_add(metrics.map(|metrics| &metrics.reconciles), 1);
                recovery_roots.insert(root.key.clone());
                begin_recovery(&tx, &root.key, now)?;
                let state = if event.path == root.path {
                    match fs::symlink_metadata(&event.path) {
                        Ok(metadata) if metadata.file_type().is_dir() => {
                            IndexedPathState::Directory
                        }
                        Ok(_) => IndexedPathState::NonDirectory,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            IndexedPathState::Missing
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                } else {
                    upsert_path(
                        &tx,
                        &event.path,
                        event.is_dir,
                        &event.actor,
                        EVENT_RECONCILE,
                        db_caches,
                    )?
                };
                if state == IndexedPathState::Directory {
                    reconcile.insert(event.path.clone());
                    if let Some(entries) = event.scanned_entries.as_ref() {
                        reconcile_scans.insert(
                            event.path.clone(),
                            ReconcileScan {
                                entries: Arc::clone(entries),
                                _lease: event.snapshot_lease.clone(),
                            },
                        );
                    }
                } else if event.path == root.path {
                    full_refresh.insert(root.key.clone());
                    recovery_roots.insert(root.key.clone());
                }
                if event.path != root.path {
                    upsert_parent_directory_once(
                        &tx,
                        root,
                        &event.path,
                        &event.actor,
                        EVENT_RECONCILE,
                        db_caches,
                        &mut touched_parents,
                    )?;
                }
                record_state_touch(&mut touched_roots, &root.key, event.at);
            }
            Action::Upsert => {
                metric_add(metrics.map(|metrics| &metrics.upserts), 1);
                let _ = upsert_path(
                    &tx,
                    &event.path,
                    event.is_dir,
                    &event.actor,
                    event.event_kind,
                    db_caches,
                )?;
                if event.event_kind == EVENT_CREATE {
                    upsert_parent_directory_once(
                        &tx,
                        root,
                        &event.path,
                        &event.actor,
                        event.event_kind,
                        db_caches,
                        &mut touched_parents,
                    )?;
                }
                record_state_touch(&mut touched_roots, &root.key, event.at);
            }
            Action::Remove => {
                metric_add(metrics.map(|metrics| &metrics.removes), 1);
                remove_path(&tx, &event.path, event.is_dir, db_caches)?;
                upsert_parent_directory_once(
                    &tx,
                    root,
                    &event.path,
                    &event.actor,
                    event.event_kind,
                    db_caches,
                    &mut touched_parents,
                )?;
                record_state_touch(&mut touched_roots, &root.key, event.at);
            }
            Action::Move => unreachable!(),
        }
    }
    maintenance::finish(&tx, db_caches, false)?;
    touch_states(&tx, touched_roots)?;
    tx.commit().map_err(|e| e.to_string())?;
    metric_add(metrics.map(|metrics| &metrics.db_transactions), 1);
    metric_elapsed(metrics.map(|metrics| &metrics.db_nanos), db_started);
    invalidate_stale_reconcile_scans(&batch, &mut reconcile_scans);
    drop(batch);
    if !full_refresh.is_empty() {
        reconcile.retain(|path| {
            !matching_root(roots, path).is_some_and(|root| full_refresh.contains(&root.key))
        });
    }
    for path in collapse_reconcile_paths(reconcile) {
        let started = Instant::now();
        let result = if let Some(scan) = reconcile_scans.remove(&path) {
            let entries = match Arc::try_unwrap(scan.entries) {
                Ok(entries) => entries,
                Err(entries) => entries.as_ref().clone(),
            };
            reconcile_subtree_from_entries(conn, &path, entries, db_caches)
        } else {
            reconcile_subtree(conn, &path, opts, db_caches)
        };
        metric_add(metrics.map(|metrics| &metrics.subtree_scans), 1);
        metric_elapsed(metrics.map(|metrics| &metrics.subtree_scan_nanos), started);
        if let Err(error) = result {
            if let Some(root) = matching_root(roots, &path) {
                update_state_error(&root.key, backend, &error)?;
                recovery_roots.insert(root.key.clone());
                full_refresh.insert(root.key.clone());
            }
        }
    }
    let mut failed_roots = Vec::new();
    for root in full_refresh {
        db_caches.clear();
        let started = Instant::now();
        let result = refresh_index_root_cancellable(&root, opts, Some(&WATCH_STOP));
        db_caches.clear();
        metric_add(metrics.map(|metrics| &metrics.refreshes), 1);
        metric_elapsed(metrics.map(|metrics| &metrics.refresh_nanos), started);
        if let Err(error) = result {
            update_state_error(&root, backend, &error)?;
            failed_roots.push((root, error));
        } else {
            mark_reconciled(&root, backend)?;
        }
    }
    for root in recovery_roots {
        if !failed_roots.iter().any(|(failed, _)| failed == &root) {
            mark_reconciled(&root, backend)?;
        }
    }
    metric_max(
        metrics.map(|metrics| &metrics.cache_high_water),
        db_caches.dirs.len() as u64 + db_caches.names.len() as u64 + db_caches.actors.len() as u64,
    );
    if !failed_roots.is_empty() {
        return Err(format!(
            "watch recovery failed for {}",
            failed_roots
                .into_iter()
                .map(|(root, error)| format!("{root}: {error}"))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    Ok(())
}

pub(super) fn invalidate_stale_reconcile_scans(
    batch: &[FsEvent],
    reconcile_scans: &mut HashMap<PathBuf, ReconcileScan>,
) {
    if reconcile_scans.is_empty() {
        return;
    }
    let mut changed_ancestors = HashSet::new();
    for event in batch {
        for path in std::iter::once(&event.path).chain(event.old_path.as_ref()) {
            let key = normalize_index_dir(path);
            for parent in Path::new(&key).ancestors().skip(1) {
                changed_ancestors.insert(parent.to_path_buf());
            }
        }
    }
    reconcile_scans
        .retain(|path, _| !changed_ancestors.contains(Path::new(&normalize_index_dir(path))));
}

pub(super) fn coalesce_batch(batch: Vec<FsEvent>) -> Vec<FsEvent> {
    let mut result = Vec::with_capacity(batch.len());
    let mut positions = HashMap::<PathBuf, usize>::new();
    for event in batch {
        if matches!(event.action, Action::Move) {
            // A rename is an ordering barrier because it changes two paths.
            // Coalescing later events across it can resurrect the old name or
            // discard an update to the new name.
            positions.clear();
            result.push(event);
            continue;
        }
        let path = event.path.clone();
        if let Some(index) = positions.get(&path).copied() {
            let previous = &result[index];
            let replace = match (previous.action, event.action) {
                (Action::Overflow, _) => false,
                (_, Action::Overflow) => true,
                (Action::Reconcile, Action::Upsert) if previous.scanned_entries.is_some() => true,
                (Action::Reconcile, Action::Upsert) => false,
                (_, Action::Reconcile) => true,
                _ => true,
            };
            if replace {
                if previous.action == Action::Reconcile
                    && previous.scanned_entries.is_some()
                    && event.action == Action::Upsert
                {
                    let mut fallback = event;
                    fallback.action = Action::Reconcile;
                    fallback.event_kind = EVENT_RECONCILE;
                    result[index] = fallback;
                } else {
                    let mut latest = event;
                    if latest.action == Action::Upsert
                        && (previous.event_kind == EVENT_CREATE
                            || previous.action == Action::Remove)
                    {
                        // Creation also changes the parent's metadata.
                        latest.event_kind = EVENT_CREATE;
                    }
                    result[index] = latest;
                }
            }
        } else {
            positions.insert(path, result.len());
            result.push(event);
        }
    }
    result
}

pub(super) fn collapse_reconcile_paths(paths: HashSet<PathBuf>) -> Vec<PathBuf> {
    let requests = fsx::hierarchy::PathRequests::new(paths);
    let mut collapsed: Vec<_> = requests
        .roots()
        .map(|(_, path)| path.to_path_buf())
        .collect();
    collapsed.sort_by_cached_key(|path| path.components().count());
    collapsed
}

pub(super) fn record_state_touch(touched: &mut HashMap<String, i64>, root: &str, at: i64) {
    touched
        .entry(root.to_string())
        .and_modify(|latest| *latest = (*latest).max(at))
        .or_insert(at);
}

fn begin_recovery(tx: &Transaction<'_>, root: &str, now: i64) -> Result<(), String> {
    let owner = current_owner();
    require_owner(
        tx.prepare_cached(
            "UPDATE watch_state SET dirty=1, status='recovering', last_event=?2, online=1
         WHERE root=?1 AND watcher_pid=?3 AND owner_boot_id=?4 AND owner_starttime=?5",
        )
        .and_then(|mut stmt| {
            stmt.execute(params![
                root,
                now,
                owner.pid,
                owner.boot_id,
                owner.starttime
            ])
        })
        .map_err(|e| e.to_string())?,
    )
}

pub(super) fn touch_states(
    tx: &Transaction<'_>,
    touched: HashMap<String, i64>,
) -> Result<(), String> {
    let mut statement = tx
        .prepare_cached(
            "UPDATE watch_state SET last_event=?2, generation=generation+1,
         online=1 WHERE root=?1 AND watcher_pid=?3 AND owner_boot_id=?4 AND owner_starttime=?5",
        )
        .map_err(|e| e.to_string())?;
    for (root, at) in touched {
        tx.prepare_cached("DELETE FROM index_meta WHERE key=?1")
            .map_err(|e| e.to_string())?
            .execute([index_fingerprint_key(&root)])
            .map_err(|e| e.to_string())?;
        let owner = current_owner();
        require_owner(
            statement
                .execute(params![
                    root,
                    at / 1_000_000_000,
                    owner.pid,
                    owner.boot_id,
                    owner.starttime
                ])
                .map_err(|e| e.to_string())?,
        )?;
    }
    Ok(())
}
