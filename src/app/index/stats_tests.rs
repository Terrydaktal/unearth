use rusqlite::Connection;

#[test]
fn stats_delta_migration_is_idempotent_and_skips_noops() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE entries(dir_id INTEGER, kind INTEGER, allocated_size INTEGER, link_count INTEGER, mtime INTEGER, size INTEGER);
         CREATE TABLE dir_stats(dir_id INTEGER PRIMARY KEY, allocated_size INTEGER, files INTEGER, dirs INTEGER, missing_sizes INTEGER, missing_hardlink_metadata INTEGER,
             logical_size INTEGER NOT NULL DEFAULT 0, logical_files INTEGER NOT NULL DEFAULT 0,
             missing_logical_sizes INTEGER NOT NULL DEFAULT 0, logical_overflow INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE writes(n INTEGER);
         CREATE TRIGGER count_updates AFTER UPDATE ON dir_stats BEGIN INSERT INTO writes VALUES(1); END;
         CREATE TRIGGER entries_stats_au AFTER UPDATE ON entries BEGIN INSERT INTO writes VALUES(100); END;
         INSERT INTO entries VALUES(1, 0, 4096, 1, 0, 4096);
         INSERT INTO dir_stats(dir_id,allocated_size,files,dirs,missing_sizes,missing_hardlink_metadata,logical_size,logical_files)
             VALUES(1, 4096, 1, 0, 0, 0, 4096, 1);",
    ).unwrap();
    conn.execute_batch(include_str!("stats_update.sql"))
        .unwrap();
    // Older writers use IF NOT EXISTS with this name; retaining it prevents
    // them from adding a second, unconditional stats trigger after an upgrade.
    conn.execute_batch("CREATE TRIGGER IF NOT EXISTS entries_stats_au AFTER UPDATE ON entries BEGIN INSERT INTO writes VALUES(100); END;").unwrap();
    assert!(conn.query_row("SELECT instr(sql, 'fsx-net-delta-v2') > 0 FROM sqlite_master WHERE name='entries_stats_au'", [], |row| row.get::<_, bool>(0)).unwrap());
    conn.execute_batch(include_str!("stats_update.sql"))
        .unwrap();
    conn.execute(
        "UPDATE entries SET mtime=1, allocated_size=4096, link_count=2",
        [],
    )
    .unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM writes", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    conn.execute("UPDATE entries SET allocated_size=8192", [])
        .unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM writes", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row("SELECT allocated_size FROM dir_stats", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        8192
    );
    conn.execute(
        "UPDATE entries SET kind=1, allocated_size=NULL, link_count=NULL",
        [],
    )
    .unwrap();
    let totals = conn.query_row("SELECT allocated_size, files, dirs, missing_sizes, missing_hardlink_metadata FROM dir_stats WHERE dir_id=1", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?))).unwrap();
    assert_eq!(totals, (0, 0, 1, 1, 1));
    conn.execute(
        "UPDATE entries SET dir_id=2, kind=0, allocated_size=1024, link_count=1",
        [],
    )
    .unwrap();
    let old = conn.query_row("SELECT files+dirs+missing_sizes+missing_hardlink_metadata+allocated_size FROM dir_stats WHERE dir_id=1", [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(old, 0);
    assert_eq!(
        conn.query_row(
            "SELECT allocated_size FROM dir_stats WHERE dir_id=2",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1024
    );
}

fn legacy_stats_fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE entries(id INTEGER PRIMARY KEY, dir_id INTEGER, kind INTEGER,
                 size INTEGER, allocated_size INTEGER, link_count INTEGER, mtime INTEGER);
         CREATE INDEX idx_entries_dir ON entries(dir_id);
         CREATE TABLE dirs(id INTEGER PRIMARY KEY, path TEXT);
         CREATE TABLE dir_stats(dir_id INTEGER PRIMARY KEY, allocated_size INTEGER,
                 files INTEGER, dirs INTEGER, missing_sizes INTEGER, missing_hardlink_metadata INTEGER);
         CREATE TABLE index_meta(key TEXT PRIMARY KEY, value TEXT);
         INSERT INTO index_meta VALUES('dir_stats_version','1');
         INSERT INTO dirs VALUES(1,'/r'), (2,'/r/a');
         INSERT INTO entries VALUES(1,1,0,11,4096,1,0), (2,1,1,4096,4096,2,0),
             (3,1,2,90,0,1,0), (4,1,0,NULL,NULL,NULL,0);
         INSERT INTO dir_stats VALUES(1,8192,3,1,1,1);",
    ).unwrap();
    conn
}

fn assert_direct_counters(conn: &Connection) {
    let mut statement = conn.prepare("SELECT dir_id FROM dir_stats").unwrap();
    let ids = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for id in ids {
        let expected: (i64, i64, i64) = conn
            .query_row(
                "SELECT COALESCE(SUM(CASE WHEN kind=0 THEN size ELSE 0 END),0),
                COALESCE(SUM(kind=0),0), COALESCE(SUM(kind=0 AND size IS NULL),0)
             FROM entries WHERE dir_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let actual: (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT logical_size,logical_files,missing_logical_sizes,logical_overflow
             FROM dir_stats WHERE dir_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!((actual.0, actual.1, actual.2), expected, "directory {id}");
        assert_eq!(actual.3, 0);
    }
}

#[test]
fn logical_stats_migrate_idempotently_and_track_null_kind_move_delete_transitions() {
    let conn = legacy_stats_fixture();
    super::migrate_logical_directory_stats(&conn).unwrap();
    assert_direct_counters(&conn);
    let allocated: i64 = conn
        .query_row(
            "SELECT allocated_size FROM dir_stats WHERE dir_id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(allocated, 8192);
    // Idempotent migration must leave exact counters unchanged.
    let writes_before = conn
        .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
        .unwrap();
    super::migrate_logical_directory_stats(&conn).unwrap();
    let writes_after = conn
        .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
        .unwrap();
    assert_eq!(
        writes_before, writes_after,
        "completed migration must be read-only"
    );
    for command in [
        "INSERT INTO entries VALUES(5,2,0,19,4096,1,0)",
        "UPDATE entries SET size=21 WHERE id=1",
        "UPDATE entries SET size=7,allocated_size=4096,link_count=1 WHERE id=4",
        "UPDATE entries SET size=NULL WHERE id=1",
        "UPDATE entries SET kind=0,size=3 WHERE id=3",
        "UPDATE entries SET kind=1 WHERE id=4",
        "UPDATE entries SET dir_id=2,kind=0,size=15 WHERE id=2",
        "UPDATE entries SET dir_id=1,size=NULL WHERE id=5",
        "DELETE FROM entries WHERE id=3",
        "DELETE FROM entries WHERE id=2",
    ] {
        conn.execute_batch(command).unwrap();
        assert_direct_counters(&conn);
    }
    super::migrate_logical_directory_stats(&conn).unwrap();
    assert_direct_counters(&conn);
}

#[test]
fn failed_logical_migration_rolls_back_columns_triggers_and_version() {
    let conn = legacy_stats_fixture();
    conn.execute_batch("INSERT INTO entries VALUES(5,2,0,'not-an-integer',0,1,0)")
        .unwrap();
    assert!(super::migrate_logical_directory_stats(&conn).is_err());
    assert_eq!(
        conn.query_row(
            "SELECT value FROM index_meta WHERE key='dir_stats_version'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "1"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('dir_stats') WHERE name='logical_size'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='entries_stats_au'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn logical_overflow_keeps_index_writes_valid_and_uses_exact_sum_fallback() {
    let conn = legacy_stats_fixture();
    super::migrate_logical_directory_stats(&conn).unwrap();
    conn.execute("INSERT INTO entries VALUES(5,2,0,?1,0,1,0)", [i64::MAX])
        .unwrap();
    conn.execute_batch("INSERT INTO entries VALUES(6,2,0,1,0,1,0)")
        .unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT logical_overflow FROM dir_stats WHERE dir_id=2",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert!(conn
        .query_row(
            "SELECT SUM(size) FROM entries WHERE dir_id=2 AND kind=0",
            [],
            |row| row.get::<_, i64>(0)
        )
        .is_err());
    // A sticky overflow marker remains safe after deletion: the query falls back
    // to the entries and recovers the exact now-representable value.
    conn.execute_batch("DELETE FROM entries WHERE id=6")
        .unwrap();
    let mut opts =
        super::super::super::cli::parse_args_from(["--sizes".into(), "*".into(), "/r".into()])
            .unwrap();
    opts.sizes = true;
    let mut cache = super::super::super::model::DirStatsCache::default();
    let items = [super::super::super::model::SearchResult {
        path: "/r/a/".into(),
        path_encoded: true,
        is_dir: true,
        is_symlink: false,
        metadata: None,
        indexed_activity_nanos: None,
        indexed_size: None,
    }];
    super::super::query::populate_indexed_dirsize_cache(&conn, "/r", &items, &opts, &mut cache)
        .unwrap();
    assert_eq!(cache.bytes_map["/r/a"], i64::MAX as u64);
}
