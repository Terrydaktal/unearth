use super::*;

#[cfg(target_os = "linux")]
fn private_inotify(root: &Path) -> InotifyWatcher {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    InotifyWatcher {
        fd,
        roots: vec![RootState {
            key: normalize_index_dir(root),
            path: root.into(),
        }],
        paths: HashMap::new(),
        path_to_wd: BTreeMap::new(),
        links: link_guards::LinkGuards::new(),
        pending_moves: HashMap::new(),
        pending_self_moves: HashMap::new(),
        recently_rebased: HashMap::new(),
        mounted: BTreeMap::new(),
        last_mount_check: std::time::Instant::now(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn watcher_and_refresh_agree_on_native_names_and_do_not_follow_links() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root%");
    fs::create_dir_all(root.join("dir")).unwrap();
    fs::write(root.join("dir/file"), b"contents").unwrap();
    fs::write(root.join("%FF"), b"literal").unwrap();
    fs::write(root.join(OsStr::from_bytes(b"\xff")), b"raw").unwrap();
    std::os::unix::fs::symlink("dir", root.join("alias")).unwrap();
    let mut watcher = private_inotify(&root);
    let projection = |entries: Vec<ScannedIndexEntry>| {
        let mut output = entries
            .into_iter()
            .map(|e| (e.path, e.kind))
            .collect::<Vec<_>>();
        output.sort();
        output
    };
    let observed = projection(
        watcher
            .walk_recursive(&root, true, None, None)
            .unwrap()
            .unwrap(),
    );
    let refreshed = projection(
        scan_index_root_cancellable(&root, &normalize_index_dir(&root), 2, None).unwrap(),
    );
    assert_eq!(observed, refreshed);
    assert_eq!(observed.len(), 5);
    assert_eq!(watcher.paths.len(), 2);
    fs::rename(&root, temp.path().join("moved")).unwrap();
    assert!(watcher.walk_recursive(&root, true, None, None).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn capped_snapshot_keeps_watch_coverage_and_can_rescan_every_entry() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("target/nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("file"), b"fresh").unwrap();
    let mut watcher = private_inotify(root.path());
    watcher.links = link_guards::LinkGuards::capped(2);
    assert!(watcher
        .walk_recursive(root.path(), true, None, Some(1))
        .unwrap()
        .is_none());
    assert_eq!(watcher.paths.len(), 3);
    assert!(watcher.path_to_wd.contains_key(nested.as_path()));
    let entries = watcher
        .walk_recursive(root.path(), true, None, None)
        .unwrap()
        .unwrap();
    assert!(entries
        .iter()
        .any(|entry| entry.path == normalize_index_dir(&nested.join("file"))));

    // The budget counts names, even when one descriptor covers two
    // hardlinks. Directory watches always survive guard reclamation.
    let wd = watcher.path_to_wd[nested.as_path()];
    fs::hard_link(nested.join("file"), nested.join("second")).unwrap();
    fs::write(nested.join("third"), b"other").unwrap();
    watcher.guard_file(wd, &nested.join("second"));
    watcher.guard_file(wd, &nested.join("third"));
    assert_eq!(watcher.links.usage(), (2, 1));
    watcher.release_name(wd, OsStr::new("second"));
    watcher.guard_file(wd, &nested.join("third"));
    assert_eq!(watcher.links.usage(), (2, 2));
    watcher.release_children(wd);
    assert_eq!(watcher.links.usage(), (0, 0));
    watcher.guard_file(wd, &nested.join("third"));
    assert!(watcher.links.active());
    watcher.release_guards();
    watcher.guard_file(wd, &nested.join("third"));
    assert!(!watcher.links.active());
    assert_eq!(watcher.paths.len(), 3);
}

#[test]
fn snapshot_budget_exhaustion_retains_full_reconciliation_event() {
    let (mut tx, rx) = event_queue(4);
    tx.snapshot_budget = SnapshotBudget::new(0);
    let mut reconcile = event(
        Action::Reconcile,
        PathBuf::from("/tmp/snapshot-budget"),
        true,
        "test",
        Actor::unknown(),
    );
    reconcile.scanned_entries = Some(Arc::new(Vec::with_capacity(1)));
    tx.send(reconcile).unwrap();
    let retained = rx.inner.recv().unwrap();
    assert_eq!(retained.action, Action::Reconcile);
    assert!(retained.scanned_entries.is_none());
    assert!(retained.snapshot_lease.is_none());
}

#[test]
fn reconciliation_ancestry_handles_many_disjoint_paths_and_both_move_sides() {
    let paths: HashSet<_> = (0..4096)
        .flat_map(|i| {
            [
                PathBuf::from(format!("/r/d{i}")),
                PathBuf::from(format!("/r/d{i}/target/nested")),
            ]
        })
        .collect();
    assert_eq!(collapse_reconcile_paths(paths).len(), 4096);
    let mut scans = HashMap::from_iter(["/r/a", "/r/b", "/r/ab"].map(|p| {
        (
            PathBuf::from(p),
            ReconcileScan {
                entries: Arc::new(Vec::new()),
                _lease: None,
            },
        )
    }));
    let mut moved = event(
        Action::Move,
        PathBuf::from("/r/b/new"),
        false,
        "test",
        Actor::unknown(),
    );
    moved.old_path = Some(PathBuf::from("/r/a/old"));
    invalidate_stale_reconcile_scans(&[moved], &mut scans);
    assert_eq!(scans.len(), 1);
    assert!(scans.contains_key(Path::new("/r/ab")));
}

#[cfg(target_os = "linux")]
#[test]
fn inotify_directory_move_reuses_pooled_watch_paths() {
    let old = PathBuf::from("/tmp/unearth-watch-old");
    let child = old.join("child");
    let new = PathBuf::from("/tmp/unearth-watch-new");
    let old_shared = Arc::<Path>::from(old.as_path());
    let child_shared = Arc::<Path>::from(child.as_path());
    let mut watcher = InotifyWatcher {
        fd: -1,
        roots: Vec::new(),
        paths: HashMap::from([(1, Arc::clone(&old_shared)), (2, Arc::clone(&child_shared))]),
        path_to_wd: BTreeMap::from([(old_shared, 1), (child_shared, 2)]),
        links: link_guards::LinkGuards::new(),
        pending_moves: HashMap::new(),
        pending_self_moves: HashMap::from([
            (1, (old.clone(), std::time::Instant::now())),
            (2, (child, std::time::Instant::now())),
        ]),
        recently_rebased: HashMap::new(),
        mounted: BTreeMap::new(),
        last_mount_check: std::time::Instant::now(),
    };

    assert!(watcher.update_watches_after_move(&old, &new));
    for (wd, expected) in [(1, new.clone()), (2, new.join("child"))] {
        let shared = watcher.paths.get(&wd).unwrap();
        assert_eq!(shared.as_ref(), expected);
        assert_eq!(watcher.path_to_wd.get(shared), Some(&wd));
        assert_eq!(Arc::strong_count(shared), 2);
        assert!(!watcher.pending_self_moves.contains_key(&wd));
        assert!(watcher.recently_rebased.contains_key(&wd));
    }
    let raw = new.join(OsStr::from_bytes(b"\xffraw"));
    let sibling = new.with_file_name("unearth-watch-newer");
    let raw_sibling = old.with_file_name(OsStr::from_bytes(b"unearth-watch-old\xff"));
    for (wd, path) in [(3, &raw), (4, &sibling), (5, &raw_sibling)] {
        let path: Arc<Path> = Arc::from(path.as_path());
        watcher.paths.insert(wd, Arc::clone(&path));
        watcher.path_to_wd.insert(path, wd);
    }
    assert!(watcher.update_watches_after_move(&new, &old));
    assert_eq!(
        watcher.paths[&3].as_ref(),
        old.join(OsStr::from_bytes(b"\xffraw"))
    );
    watcher.remove_watches_below(&old);
    assert_eq!(watcher.paths.len(), 2);
    assert_eq!(watcher.path_to_wd.len(), 2);
    assert_eq!(watcher.paths[&4].as_ref(), sibling);
    assert_eq!(watcher.paths[&5].as_ref(), raw_sibling);
}

fn live_entry_test_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE index_meta(key TEXT PRIMARY KEY,value TEXT); CREATE TABLE strings (
             id INTEGER PRIMARY KEY,
             value TEXT NOT NULL UNIQUE
         );
         CREATE TABLE dirs (
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE
         );
         CREATE TABLE actors (
             id INTEGER PRIMARY KEY,
             executable TEXT NOT NULL UNIQUE,
             classification TEXT NOT NULL,
             first_seen INTEGER NOT NULL,
             last_seen INTEGER NOT NULL
         );
         CREATE TABLE entries (
             id INTEGER PRIMARY KEY,
             dir_id INTEGER NOT NULL,
             name_id INTEGER NOT NULL,
             kind INTEGER NOT NULL,
             mtime INTEGER,
             size INTEGER,
             allocated_size INTEGER,
             activity INTEGER,
             device INTEGER,
             inode INTEGER,
             link_count INTEGER,
             event_kind INTEGER,
             actor_id INTEGER,
             actor_uid INTEGER,
             actor_pid INTEGER,
             event_at INTEGER,
             UNIQUE(dir_id, name_id, kind)
         );",
    )
    .unwrap();
    maintenance::install(&conn).unwrap();
    conn
}

#[test]
fn subtree_reconciliation_preserves_case_and_prefix_siblings_and_refreshes_observations() {
    let base = tempfile::tempdir().unwrap();
    let tree = base.path().join("Case%_");
    let mut conn = live_entry_test_db();
    let mut caches = DbCaches::default();
    let mut files = Vec::new();
    for tree in [
        &tree,
        &base.path().join("case%_"),
        &base.path().join("Case%_next"),
    ] {
        let sub = tree.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let file = sub.join("item");
        fs::write(&file, b"x").unwrap();
        let tx = conn.transaction().unwrap();
        upsert_path(
            &tx,
            &file,
            false,
            &Actor::reconcile(),
            EVENT_RECONCILE,
            &mut caches,
        )
        .unwrap();
        tx.commit().unwrap();
        files.push(file);
    }
    let scanned = scan_index_root_cancellable(&tree, &normalize_index_dir(&tree), 1, None).unwrap();
    fs::write(&files[0], b"fresh size").unwrap();
    reconcile_subtree_from_entries(&mut conn, &tree, scanned, &mut caches).unwrap();
    for (path, size) in files.iter().zip([10_i64, 1, 1]) {
        assert_eq!(conn.query_row(
            "SELECT e.size FROM entries e JOIN dirs d ON d.id=e.dir_id JOIN strings s ON s.id=e.name_id WHERE d.path || '/' || s.value=?1",
            [normalize_index_dir(path)], |r| r.get::<_, i64>(0)).unwrap(), size);
    }
    // No real root is scanned: '/'' here is exclusively the key of an
    // in-memory database. Its own ID remains valid for subsequent upserts.
    let root_id: i64 = conn
        .query_row("SELECT id FROM dirs WHERE path='/'", [], |r| r.get(0))
        .unwrap();
    reconcile_subtree_from_entries(&mut conn, Path::new("/"), Vec::new(), &mut caches).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM dirs WHERE id=?1 AND path='/'",
            [root_id],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn event_queue_coalesces_only_pending_modify_events() {
    let path = PathBuf::from("/tmp/unearth-queue-test");
    let (tx, rx) = event_queue(4);
    let mut first = event(
        Action::Upsert,
        path.clone(),
        false,
        "test",
        Actor::unknown(),
    );
    first.event_kind = EVENT_MODIFY;
    tx.send(first.clone()).unwrap();
    tx.send(first.clone()).unwrap();
    assert_eq!(rx.inner.len(), 1);

    let dequeued = rx.try_recv().unwrap();
    assert_eq!(dequeued.path, path);
    tx.send(first).unwrap();
    assert_eq!(rx.inner.len(), 1);
}

#[test]
fn clock_cache_remains_bounded_and_keeps_new_entries() {
    let mut cache = ClockCache::new(2);
    cache.insert("old".to_string(), 1);
    cache.insert("hot".to_string(), 2);
    cache.insert("new".to_string(), 3);
    assert_eq!(cache.entries.len(), 2);
    assert_eq!(cache.get("new"), Some(&3));
    assert!(!cache.contains_key("old"));
}

#[test]
fn batch_state_touch_uses_latest_time_and_one_generation() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE index_meta(key TEXT PRIMARY KEY,value TEXT); CREATE TABLE watch_state (
             root TEXT PRIMARY KEY,
             generation INTEGER NOT NULL,
             last_event INTEGER,
             online INTEGER NOT NULL, watcher_pid INTEGER, owner_boot_id TEXT, owner_starttime INTEGER
        );
        INSERT INTO watch_state VALUES ('/tmp/root', 7, NULL, 0, NULL, NULL, NULL);",
    )
    .unwrap();
    let owner = current_owner();
    conn.execute(
        "UPDATE watch_state SET watcher_pid=?1, owner_boot_id=?2, owner_starttime=?3",
        params![owner.pid, owner.boot_id, owner.starttime],
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    let mut touched = HashMap::new();
    record_state_touch(&mut touched, "/tmp/root", 2_000_000_000);
    record_state_touch(&mut touched, "/tmp/root", 1_000_000_000);
    touch_states(&tx, touched).unwrap();
    tx.commit().unwrap();
    let state: (i64, i64, i64) = conn
        .query_row(
            "SELECT generation, last_event, online FROM watch_state WHERE root='/tmp/root'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, (8, 2, 1));
    conn.execute("UPDATE watch_state SET watcher_pid=watcher_pid+1", [])
        .unwrap();
    let tx = conn.transaction().unwrap();
    assert!(touch_states(
        &tx,
        HashMap::from([("/tmp/root".to_owned(), 3_000_000_000)])
    )
    .is_err());
    assert_eq!(
        tx.query_row("SELECT generation FROM watch_state", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        8
    );
}

#[test]
fn coalescing_preserves_reconcile_over_later_upsert() {
    let path = PathBuf::from("/tmp/unearth-watch-test");
    let batch = vec![
        event(Action::Upsert, path.clone(), true, "test", Actor::unknown()),
        event(
            Action::Reconcile,
            path.clone(),
            true,
            "test",
            Actor::unknown(),
        ),
        event(Action::Upsert, path, true, "test", Actor::unknown()),
    ];
    let result = coalesce_batch(batch);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].action, Action::Reconcile);
}

#[test]
fn pre_scanned_reconcile_is_invalidated_by_child_event() {
    let root = PathBuf::from("/tmp/unearth-watch-test");
    let child = root.join("child");
    let mut reconcile = event(
        Action::Reconcile,
        root.clone(),
        true,
        "test",
        Actor::unknown(),
    );
    reconcile.scanned_entries = Some(Arc::new(Vec::new()));
    let batch = vec![
        reconcile,
        event(Action::Upsert, child, false, "test", Actor::unknown()),
    ];
    let mut scans = HashMap::from([(
        root,
        ReconcileScan {
            entries: Arc::new(Vec::new()),
            _lease: None,
        },
    )]);

    invalidate_stale_reconcile_scans(&batch, &mut scans);

    assert!(scans.is_empty());
}

#[test]
fn coalescing_never_discards_overflow_recovery() {
    let path = PathBuf::from("/tmp/unearth-watch-test");
    let batch = vec![
        event(
            Action::Overflow,
            path.clone(),
            true,
            "test",
            Actor::unknown(),
        ),
        event(Action::Upsert, path, true, "test", Actor::unknown()),
    ];
    let result = coalesce_batch(batch);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].action, Action::Overflow);
}

#[test]
fn coalescing_does_not_reorder_events_across_moves() {
    let old = PathBuf::from("/tmp/unearth-watch-old");
    let new = PathBuf::from("/tmp/unearth-watch-new");
    let mut moved = event(Action::Move, new.clone(), false, "test", Actor::unknown());
    moved.old_path = Some(old.clone());
    let batch = vec![
        event(Action::Upsert, old, false, "test", Actor::unknown()),
        moved,
        event(Action::Upsert, new, false, "test", Actor::unknown()),
    ];
    let result = coalesce_batch(batch);
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].action, Action::Upsert);
    assert_eq!(result[1].action, Action::Move);
    assert_eq!(result[2].action, Action::Upsert);
}

#[test]
fn upsert_state_converges_an_empty_directory_and_its_deletion() {
    let path = std::env::temp_dir().join(format!(
        "unearth-empty-dir-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    fs::create_dir(&path).unwrap();
    let mut conn = live_entry_test_db();
    let mut caches = DbCaches::default();
    let tx = conn.transaction().unwrap();
    let state = upsert_path(
        &tx,
        &path,
        true,
        &Actor::reconcile(),
        EVENT_RECONCILE,
        &mut caches,
    )
    .unwrap();
    assert_eq!(state, IndexedPathState::Directory);
    tx.commit().unwrap();
    let indexed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM entries e
             JOIN dirs d ON d.id=e.dir_id
             JOIN strings s ON s.id=e.name_id
             WHERE d.path || '/' || s.value=?1 AND e.kind=1",
            [normalize_index_dir(&path)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 1);

    fs::remove_dir(&path).unwrap();
    let tx = conn.transaction().unwrap();
    let state = upsert_path(
        &tx,
        &path,
        true,
        &Actor::reconcile(),
        EVENT_RECONCILE,
        &mut caches,
    )
    .unwrap();
    assert_eq!(state, IndexedPathState::Missing);
    tx.commit().unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn indexed_directory_move_rewrites_descendants_without_a_rescan() {
    let base = std::env::temp_dir().join(format!(
        "unearth-move-dir-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    let old = base.join("old");
    let child = old.join("child");
    let file = child.join("file.txt");
    fs::create_dir_all(&child).unwrap();
    fs::write(&file, b"test").unwrap();
    let mut conn = live_entry_test_db();
    let mut caches = DbCaches::default();
    {
        let tx = conn.transaction().unwrap();
        for (path, is_dir) in [(&old, true), (&child, true), (&file, false)] {
            upsert_path(
                &tx,
                path,
                is_dir,
                &Actor::unknown(),
                EVENT_CREATE,
                &mut caches,
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let new = base.join("new");
    fs::rename(&old, &new).unwrap();
    let tx = conn.transaction().unwrap();
    assert!(
        move_indexed_directory(&tx, &old, &new, &Actor::unknown(), EVENT_MOVE, &mut caches,)
            .unwrap()
    );
    tx.commit().unwrap();

    let old_key = normalize_index_dir(&old);
    let new_key = normalize_index_dir(&new);
    let old_prefix = index_path_prefix(&old_key);
    let new_prefix = index_path_prefix(&new_key);
    let old_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM dirs WHERE path=?1 OR path LIKE ?2",
            params![old_key, format!("{old_prefix}%")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_count, 0);
    let new_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM dirs WHERE path=?1 OR path LIKE ?2",
            params![new_key, format!("{new_prefix}%")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(new_count, 2);
    let file_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM entries e
             JOIN dirs d ON d.id=e.dir_id
             JOIN strings s ON s.id=e.name_id
             WHERE d.path=?1 AND s.value='file.txt' AND e.kind=0",
            [normalize_index_dir(&new.join("child"))],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(file_count, 1);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn reconciliation_collapses_nested_paths_to_the_oldest_ancestor() {
    let paths = HashSet::from([
        PathBuf::from("/home/user/project"),
        PathBuf::from("/home/user/project/src"),
        PathBuf::from("/home/user/project/src/bin"),
        PathBuf::from("/home/user/other"),
    ]);
    let result = collapse_reconcile_paths(paths);
    assert_eq!(
        result,
        vec![
            PathBuf::from("/home/user/other"),
            PathBuf::from("/home/user/project")
        ]
    );
}

#[test]
fn reconciliation_does_not_collapse_sibling_prefixes() {
    let paths = HashSet::from([
        PathBuf::from("/home/user/app"),
        PathBuf::from("/home/user/apple"),
    ]);
    let result = collapse_reconcile_paths(paths);
    assert_eq!(result.len(), 2);
}

#[test]
fn root_matching_does_not_cross_name_boundaries() {
    let roots = ["/home", "/100%", "/etc"].map(|path| {
        let path = PathBuf::from(path);
        RootState {
            key: normalize_index_dir(&path),
            path,
        }
    });
    assert!(matching_root(&roots, Path::new("/home/user")).is_some());
    assert!(matching_root(&roots, Path::new("/home2/user")).is_none());
    assert_eq!(
        matching_root(&roots, Path::new("/100%/file")).unwrap().key,
        "/100%25"
    );
    assert!(matching_root(&roots, Path::new("/100%25/file")).is_none());
    let roots = [RootState {
        path: "/".into(),
        key: "/".into(),
    }];
    assert!(matching_root(&roots, Path::new("/etc")).is_some());
}

#[cfg(unix)]
#[test]
fn current_process_has_a_stable_owner_identity() {
    let owner = current_owner();
    assert_eq!(owner.pid, i64::from(std::process::id()));
    assert!(!owner.boot_id.is_empty());
    assert!(owner.starttime > 0);
    assert!(owner_is_alive(
        Some(owner.pid),
        Some(&owner.boot_id),
        Some(owner.starttime)
    ));
}

#[test]
fn periodic_reconciliation_is_opt_in() {
    assert_eq!(periodic_reconcile_interval_from(None), None);
    assert_eq!(periodic_reconcile_interval_from(Some("0")), None);
    assert_eq!(periodic_reconcile_interval_from(Some("invalid")), None);
    assert_eq!(
        periodic_reconcile_interval_from(Some("3600")),
        Some(Duration::from_secs(3600))
    );
}

#[test]
fn high_water_metric_only_moves_forward() {
    let value = AtomicU64::new(3);
    metric_max(Some(&value), 2);
    assert_eq!(value.load(Ordering::Relaxed), 3);
    metric_max(Some(&value), 9);
    assert_eq!(value.load(Ordering::Relaxed), 9);
}

#[cfg(target_os = "linux")]
#[test]
fn vanished_watch_paths_are_transient() {
    assert!(transient_watch_path_error(
        &std::io::Error::from_raw_os_error(libc::ENOENT)
    ));
    assert!(transient_watch_path_error(
        &std::io::Error::from_raw_os_error(libc::ENOTDIR)
    ));
    assert!(!transient_watch_path_error(
        &std::io::Error::from_raw_os_error(libc::EACCES)
    ));
}
