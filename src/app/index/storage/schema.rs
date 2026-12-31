use super::*;

pub(crate) fn migrate_logical_directory_stats(conn: &Connection) -> Result<(), String> {
    let ready =
        |conn: &Connection| -> bool {
            conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM index_meta WHERE key='dir_stats_version' AND value='2')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE name='entries_stats_au'
                           AND instr(sql, 'fsx-logical-stats-v1') > 0)",
            [], |row| row.get(0),
        ).unwrap_or(false)
        };
    if ready(conn) {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if ready(&tx) {
        return tx.commit().map_err(|e| e.to_string());
    }
    let columns = {
        let mut statement = tx
            .prepare("PRAGMA table_info(dir_stats)")
            .map_err(|e| e.to_string())?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        columns
    };
    for column in [
        "logical_size",
        "logical_files",
        "missing_logical_sizes",
        "logical_overflow",
    ] {
        if !columns.iter().any(|existing| existing == column) {
            tx.execute_batch(&format!(
                "ALTER TABLE dir_stats ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"
            ))
            .map_err(|e| e.to_string())?;
        }
    }
    tx.execute_batch(include_str!("../stats_update.sql"))
        .map_err(|e| e.to_string())?;
    tx.execute("UPDATE dir_stats SET logical_size=0, logical_files=0, missing_logical_sizes=0, logical_overflow=0", [])
        .map_err(|e| e.to_string())?;
    {
        let mut source = tx
            .prepare("SELECT dir_id, size FROM entries WHERE kind=0 ORDER BY dir_id")
            .map_err(|e| e.to_string())?;
        let mut update = tx
            .prepare(
                "UPDATE dir_stats SET logical_size=?2, logical_files=?3,
                   missing_logical_sizes=?4, logical_overflow=?5 WHERE dir_id=?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = source.query([]).map_err(|e| e.to_string())?;
        let mut current = None;
        let (mut bytes, mut files, mut missing, mut overflow) = (0i64, 0i64, 0i64, false);
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let dir: i64 = row.get(0).map_err(|e| e.to_string())?;
            if current.is_some_and(|previous| previous != dir) {
                update
                    .execute(params![current, bytes, files, missing, overflow])
                    .map_err(|e| e.to_string())?;
                (bytes, files, missing, overflow) = (0, 0, 0, false);
            }
            current = Some(dir);
            files = files.checked_add(1).ok_or("logical file count overflow")?;
            match row.get::<_, Option<i64>>(1).map_err(|e| e.to_string())? {
                Some(size) if !overflow => match bytes.checked_add(size) {
                    Some(total) => bytes = total,
                    None => {
                        bytes = 0;
                        overflow = true;
                    }
                },
                None => {
                    missing = missing
                        .checked_add(1)
                        .ok_or("missing logical size count overflow")?
                }
                _ => {}
            }
        }
        if current.is_some() {
            update
                .execute(params![current, bytes, files, missing, overflow])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO index_meta(key, value) VALUES ('dir_stats_version', '2')",
        [],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

pub(crate) fn initialize_index_db() -> Result<Connection, String> {
    let path = index_db_path().ok_or_else(|| "Could not determine fsx cache dir".to_string())?;
    let custom_database = std::env::var_os("FSX_INDEX_DB").is_some();
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let parent_existed = fs::symlink_metadata(parent).is_ok();
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let metadata = fs::symlink_metadata(parent).map_err(|e| e.to_string())?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("index database parent must be a real directory".to_string());
        }
        // The default cache owns its directory hierarchy. A custom database
        // may live in a project/shared directory; never chmod an arbitrary
        // existing ancestor just because FSX_INDEX_DB points there.
        if !custom_database || !parent_existed {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        if !custom_database {
            if let Some(cache_root) = parent.parent() {
                fs::set_permissions(cache_root, fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    migrate_legacy_index(&path)?;
    let conn = Connection::open(&path).map_err(|e| e.to_string())?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    deadline::configure(&conn, Duration::from_secs(30))?;
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -8192;
        CREATE TABLE IF NOT EXISTS strings (
            id INTEGER PRIMARY KEY,
            value TEXT NOT NULL UNIQUE
        );
        CREATE TABLE IF NOT EXISTS dirs (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL UNIQUE
        );
        CREATE TABLE IF NOT EXISTS entries (
            id INTEGER PRIMARY KEY,
            dir_id INTEGER NOT NULL,
            name_id INTEGER NOT NULL,
            kind INTEGER NOT NULL,
            mtime INTEGER,
            size INTEGER,
            allocated_size INTEGER,
            activity INTEGER,
            UNIQUE(dir_id, name_id, kind)
        );
        CREATE TABLE IF NOT EXISTS dir_stats (
            dir_id INTEGER PRIMARY KEY,
            allocated_size INTEGER NOT NULL DEFAULT 0,
            files INTEGER NOT NULL DEFAULT 0,
            dirs INTEGER NOT NULL DEFAULT 0,
            missing_sizes INTEGER NOT NULL DEFAULT 0,
            missing_hardlink_metadata INTEGER NOT NULL DEFAULT 0,
            logical_size INTEGER NOT NULL DEFAULT 0,
            logical_files INTEGER NOT NULL DEFAULT 0,
            missing_logical_sizes INTEGER NOT NULL DEFAULT 0,
            logical_overflow INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS indexed_roots (
            root TEXT PRIMARY KEY,
            refreshed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS index_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS actors (
            id INTEGER PRIMARY KEY,
            executable TEXT NOT NULL UNIQUE,
            classification TEXT NOT NULL,
            first_seen INTEGER NOT NULL,
            last_seen INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS watch_state (
            root TEXT PRIMARY KEY,
            backend TEXT NOT NULL,
            status TEXT NOT NULL,
            generation INTEGER NOT NULL DEFAULT 0,
            last_event INTEGER,
            last_reconcile INTEGER,
            dirty INTEGER NOT NULL DEFAULT 0,
            online INTEGER NOT NULL DEFAULT 1,
            watcher_pid INTEGER,
            error TEXT,
            owner_boot_id TEXT,
            owner_starttime INTEGER,
            heartbeat INTEGER
        );
        CREATE TABLE IF NOT EXISTS watch_history_state (
            root TEXT PRIMARY KEY,
            next_sequence INTEGER NOT NULL DEFAULT 0,
            dropped INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS watch_history (
            root TEXT NOT NULL,
            sequence INTEGER NOT NULL,
            recorded_at INTEGER NOT NULL,
            kind TEXT NOT NULL,
            error_code TEXT,
            detail TEXT NOT NULL,
            PRIMARY KEY(root, sequence)
        );
        CREATE INDEX IF NOT EXISTS watch_history_root_time
            ON watch_history(root, sequence);
        CREATE TABLE IF NOT EXISTS watch_tasks (
            root TEXT NOT NULL,
            name TEXT NOT NULL,
            state TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            error_code TEXT,
            error TEXT,
            PRIMARY KEY(root, name)
        );
        CREATE TABLE IF NOT EXISTS watch_config_history (
            root TEXT NOT NULL,
            sequence INTEGER NOT NULL,
            recorded_at INTEGER NOT NULL,
            source TEXT NOT NULL,
            effective TEXT NOT NULL,
            PRIMARY KEY(root, sequence)
        );
        CREATE INDEX IF NOT EXISTS watch_config_history_root_time
            ON watch_config_history(root, sequence);
        CREATE VIRTUAL TABLE IF NOT EXISTS strings_fts USING fts5(
            value,
            content='strings',
            content_rowid='id',
            tokenize='trigram'
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS dirs_fts USING fts5(
            path,
            content='dirs',
            content_rowid='id',
            tokenize='trigram'
        );
        CREATE TRIGGER IF NOT EXISTS strings_fts_ai AFTER INSERT ON strings BEGIN
            INSERT INTO strings_fts(rowid, value) VALUES (new.id, new.value);
        END;
        CREATE TRIGGER IF NOT EXISTS strings_fts_ad AFTER DELETE ON strings BEGIN
            INSERT INTO strings_fts(strings_fts, rowid, value)
            VALUES ('delete', old.id, old.value);
        END;
        CREATE TRIGGER IF NOT EXISTS strings_fts_au AFTER UPDATE ON strings BEGIN
            INSERT INTO strings_fts(strings_fts, rowid, value)
            VALUES ('delete', old.id, old.value);
            INSERT INTO strings_fts(rowid, value) VALUES (new.id, new.value);
        END;
        CREATE TRIGGER IF NOT EXISTS dirs_fts_ai AFTER INSERT ON dirs BEGIN
            INSERT INTO dirs_fts(rowid, path) VALUES (new.id, new.path);
        END;
        CREATE TRIGGER IF NOT EXISTS dirs_fts_ad AFTER DELETE ON dirs BEGIN
            INSERT INTO dirs_fts(dirs_fts, rowid, path)
            VALUES ('delete', old.id, old.path);
        END;
        CREATE TRIGGER IF NOT EXISTS dirs_fts_au AFTER UPDATE ON dirs BEGIN
            INSERT INTO dirs_fts(dirs_fts, rowid, path)
            VALUES ('delete', old.id, old.path);
            INSERT INTO dirs_fts(rowid, path) VALUES (new.id, new.path);
        END;
        CREATE INDEX IF NOT EXISTS idx_entries_dir ON entries(dir_id);
        CREATE INDEX IF NOT EXISTS idx_entries_name ON entries(name_id);
        ",
    )
    .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("PRAGMA table_info(entries)")
        .map_err(|e| e.to_string())?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for column in [
        "activity INTEGER",
        "allocated_size INTEGER",
        "device INTEGER",
        "inode INTEGER",
        "link_count INTEGER",
    ] {
        let name = column.split_whitespace().next().unwrap_or_default();
        if !columns.iter().any(|existing| existing == name) {
            conn.execute(&format!("ALTER TABLE entries ADD COLUMN {column}"), [])
                .map_err(|e| e.to_string())?;
        }
    }
    for column in [
        "event_kind INTEGER",
        "actor_id INTEGER",
        "actor_uid INTEGER",
        "actor_pid INTEGER",
        "event_at INTEGER",
    ] {
        let name = column.split_whitespace().next().unwrap_or_default();
        if !columns.iter().any(|existing| existing == name) {
            conn.execute(&format!("ALTER TABLE entries ADD COLUMN {column}"), [])
                .map_err(|e| e.to_string())?;
        }
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_entries_kind_activity ON entries(kind, activity DESC)",
        [],
    )
    .map_err(|e| e.to_string())?;
    conn.execute_batch(
        "
        DROP INDEX IF EXISTS idx_entries_hardlink_dir;
        CREATE INDEX IF NOT EXISTS idx_entries_hardlink_candidates
            ON entries(dir_id, device, inode, allocated_size)
            WHERE link_count > 1 AND kind <> 1;
        CREATE TRIGGER IF NOT EXISTS entries_stats_ai AFTER INSERT ON entries BEGIN
            INSERT INTO dir_stats(
                dir_id, allocated_size, files, dirs, missing_sizes,
                missing_hardlink_metadata
            ) VALUES (
                new.dir_id,
                COALESCE(new.allocated_size, 0),
                CASE WHEN new.kind <> 1 THEN 1 ELSE 0 END,
                CASE WHEN new.kind = 1 THEN 1 ELSE 0 END,
                CASE WHEN new.allocated_size IS NULL THEN 1 ELSE 0 END,
                CASE WHEN new.link_count IS NULL THEN 1 ELSE 0 END
            ) ON CONFLICT(dir_id) DO UPDATE SET
                allocated_size = dir_stats.allocated_size + excluded.allocated_size,
                files = dir_stats.files + excluded.files,
                dirs = dir_stats.dirs + excluded.dirs,
                missing_sizes = dir_stats.missing_sizes + excluded.missing_sizes,
                missing_hardlink_metadata = dir_stats.missing_hardlink_metadata
                    + excluded.missing_hardlink_metadata;
        END;
        CREATE TRIGGER IF NOT EXISTS entries_stats_ad AFTER DELETE ON entries BEGIN
            UPDATE dir_stats SET
                allocated_size = allocated_size - COALESCE(old.allocated_size, 0),
                files = files - CASE WHEN old.kind <> 1 THEN 1 ELSE 0 END,
                dirs = dirs - CASE WHEN old.kind = 1 THEN 1 ELSE 0 END,
                missing_sizes = missing_sizes
                    - CASE WHEN old.allocated_size IS NULL THEN 1 ELSE 0 END,
                missing_hardlink_metadata = missing_hardlink_metadata
                    - CASE WHEN old.link_count IS NULL THEN 1 ELSE 0 END
            WHERE dir_id = old.dir_id;
        END;
        CREATE TRIGGER IF NOT EXISTS dirs_stats_ad AFTER DELETE ON dirs BEGIN
            DELETE FROM dir_stats WHERE dir_id = old.id;
        END;
        ",
    )
    .map_err(|e| e.to_string())?;
    let direct_stats_version = conn
        .query_row(
            "SELECT value FROM index_meta WHERE key = 'dir_stats_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();
    if !matches!(direct_stats_version.as_str(), "1" | "2") {
        conn.execute_batch(
            "
            BEGIN IMMEDIATE;
            DELETE FROM dir_stats;
            INSERT INTO dir_stats(
                dir_id, allocated_size, files, dirs, missing_sizes,
                missing_hardlink_metadata
            )
            SELECT
                dir_id,
                COALESCE(SUM(COALESCE(allocated_size, 0)), 0),
                COALESCE(SUM(CASE WHEN kind <> 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN kind = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN allocated_size IS NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN link_count IS NULL THEN 1 ELSE 0 END), 0)
            FROM entries
            GROUP BY dir_id;
            INSERT OR REPLACE INTO index_meta(key, value)
            VALUES ('dir_stats_version', '1');
            COMMIT;
            ",
        )
        .map_err(|e| e.to_string())?;
    }
    migrate_logical_directory_stats(&conn)?;
    let mut stmt = conn
        .prepare("PRAGMA table_info(watch_state)")
        .map_err(|e| e.to_string())?;
    let watch_columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);
    for column in [
        "owner_boot_id TEXT",
        "owner_starttime INTEGER",
        "heartbeat INTEGER",
    ] {
        let name = column.split_whitespace().next().unwrap_or_default();
        if !watch_columns.iter().any(|existing| existing == name) {
            conn.execute(&format!("ALTER TABLE watch_state ADD COLUMN {column}"), [])
                .map_err(|e| e.to_string())?;
        }
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", path.display(), suffix));
        if sidecar.is_file() {
            fs::set_permissions(sidecar, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
    }
    conn.execute_batch(
        "
        DROP INDEX IF EXISTS idx_strings_value;
        DROP INDEX IF EXISTS idx_dirs_path;
        CREATE INDEX IF NOT EXISTS idx_entries_dir_kind_activity
            ON entries(dir_id, kind, activity DESC);
        PRAGMA user_version = 5;
        ",
    )
    .map_err(|e| e.to_string())?;
    ensure_index_search_ready(&conn)?;
    Ok(conn)
}
