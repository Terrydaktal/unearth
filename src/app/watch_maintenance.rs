//! Transaction-local alias repair and bounded cleanup for the event writer.
use super::*;

pub(super) fn install(conn: &Connection) -> Result<(), String> {
    conn.execute_batch("
        CREATE INDEX IF NOT EXISTS idx_entries_identity ON entries(device,inode) WHERE kind<>1;
        CREATE TABLE IF NOT EXISTS watch_alias_roots(root TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS watch_alias_checks (
            root TEXT NOT NULL, device INTEGER NOT NULL, inode INTEGER NOT NULL,
            representative INTEGER NOT NULL, PRIMARY KEY(root, device, inode)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_watch_alias_checks_inode ON watch_alias_checks(device, inode);
        CREATE VIEW IF NOT EXISTS watch_alias_probes AS
            SELECT x.root, d.path, s.value, x.device, x.inode, e.link_count,
                   e.size, e.allocated_size, e.mtime, e.kind
            FROM watch_alias_checks x LEFT JOIN entries e
              ON e.id=x.representative AND e.device=x.device AND e.inode=x.inode
            LEFT JOIN dirs d ON d.id=e.dir_id LEFT JOIN strings s ON s.id=e.name_id;
        CREATE TABLE IF NOT EXISTS displaced_names (id INTEGER PRIMARY KEY);
        CREATE TEMP TABLE IF NOT EXISTS changed_inodes (device INTEGER, inode INTEGER, PRIMARY KEY(device,inode)) WITHOUT ROWID;
        CREATE TEMP TRIGGER IF NOT EXISTS watch_added AFTER INSERT ON main.entries
            WHEN new.kind<>1 AND new.link_count>1 AND new.device IS NOT NULL AND new.inode IS NOT NULL BEGIN
            INSERT OR IGNORE INTO changed_inodes VALUES(new.device,new.inode);
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS watch_membership AFTER UPDATE OF link_count,dir_id ON main.entries
            WHEN old.kind<>1 AND old.link_count>1 AND old.device IS NOT NULL AND old.inode IS NOT NULL BEGIN
            INSERT OR IGNORE INTO changed_inodes VALUES(old.device,old.inode);
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS watch_removed AFTER DELETE ON main.entries BEGIN
            INSERT OR IGNORE INTO displaced_names VALUES(old.name_id);
            INSERT OR IGNORE INTO changed_inodes SELECT old.device,old.inode
              WHERE old.kind<>1 AND old.link_count>1 AND old.device IS NOT NULL AND old.inode IS NOT NULL;
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS watch_replaced AFTER UPDATE OF device,inode ON main.entries
            WHEN old.kind<>1 AND old.link_count>1 AND (old.device IS NOT new.device OR old.inode IS NOT new.inode)
                 AND old.device IS NOT NULL AND old.inode IS NOT NULL BEGIN
            INSERT OR IGNORE INTO changed_inodes VALUES(old.device,old.inode);
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS watch_renamed AFTER UPDATE OF name_id ON main.entries
            WHEN old.name_id<>new.name_id BEGIN
            INSERT OR IGNORE INTO displaced_names VALUES(old.name_id);
        END;
    ").map_err(|e| e.to_string())
}

// A directory watch only receives writes through names below that directory.
// Keep a representative per inode for which at least one name is not covered.
// Rebuild before announcing a clean generation. The hot path touches only the
// distinct inodes from this event batch, not the full candidate index.
pub(super) fn rebuild_checks(tx: &Transaction<'_>, root: &str) -> rusqlite::Result<()> {
    let prefix = if root == "/" {
        "/".to_owned()
    } else {
        format!("{root}/")
    };
    let end = format!("{}0", root.trim_end_matches('/'));
    tx.execute("INSERT OR IGNORE INTO watch_alias_roots VALUES(?1)", [root])?;
    tx.execute("DELETE FROM watch_alias_checks WHERE root=?1", [root])?;
    tx.execute(
        "INSERT INTO watch_alias_checks
        SELECT ?1, e.device, e.inode, MIN(e.id)
        FROM entries e INDEXED BY idx_entries_hardlink_candidates
        CROSS JOIN dirs d ON d.id=e.dir_id
        WHERE e.kind<>1 AND e.link_count>1 AND (d.path=?1 OR (d.path>=?2 AND d.path<?3))
        GROUP BY e.device, e.inode
        HAVING COUNT(*)<>MAX(e.link_count) OR MIN(e.link_count)<>MAX(e.link_count)",
        params![root, prefix, end],
    )?;
    Ok(())
}

fn update_checks(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "DELETE FROM watch_alias_checks WHERE (device,inode) IN
          (SELECT device,inode FROM changed_inodes)",
    )?
    .execute([])?;
    tx.prepare_cached(
        "INSERT INTO watch_alias_checks
        SELECT r.root, e.device, e.inode, MIN(e.id)
        FROM changed_inodes c
        CROSS JOIN entries e INDEXED BY idx_entries_identity
          ON e.device=c.device AND e.inode=c.inode AND e.kind<>1
        CROSS JOIN dirs d ON d.id=e.dir_id
        CROSS JOIN watch_alias_roots r
        WHERE e.link_count>1 AND (r.root='/' OR d.path=r.root OR
              (d.path>=r.root||'/' AND d.path<r.root||'0'))
        GROUP BY r.root,e.device,e.inode
        HAVING COUNT(*)<>MAX(e.link_count) OR MIN(e.link_count)<>MAX(e.link_count)",
    )?
    .execute([])?;
    Ok(())
}

pub(super) fn dirty(tx: &Transaction<'_>, facts: IndexMetadata) -> Result<(), String> {
    if let (Some(device), Some(inode)) = (facts.device(), facts.inode()) {
        tx.prepare_cached("INSERT OR IGNORE INTO changed_inodes VALUES(?1,?2)")
            .map_err(|e| e.to_string())?
            .execute(params![device, inode])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// A deletion can leave an alias with nlink=1. Look it up by inode, not
// by link_count. Re-stat just one surviving name per distinct dirty inode.
fn repair_aliases(tx: &Transaction<'_>) -> rusqlite::Result<bool> {
    if !tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM changed_inodes)")?
        .query_row([], |row| row.get::<_, bool>(0))?
    {
        return Ok(false);
    }
    let mut changed = false;
    let mut groups = tx.prepare_cached("SELECT device,inode FROM changed_inodes")?;
    let mut aliases = tx.prepare_cached(
        "SELECT d.path,s.value,e.kind FROM entries e INDEXED BY idx_entries_identity
        JOIN dirs d ON d.id=e.dir_id JOIN strings s ON s.id=e.name_id
        WHERE e.device=?1 AND e.inode=?2 AND e.kind<>1",
    )?;
    let mut update = tx.prepare_cached(
        "UPDATE entries SET mtime=?3,size=?4,allocated_size=?5,activity=?6,link_count=?7
         WHERE device=?1 AND inode=?2 AND kind<>1 AND
         (mtime IS NOT ?3 OR size IS NOT ?4 OR allocated_size IS NOT ?5 OR activity IS NOT ?6 OR link_count IS NOT ?7)")?;
    let mut keys = groups.query([])?;
    while let Some(row) = keys.next()? {
        let device = row.get::<_, i64>(0)?;
        let inode = row.get::<_, i64>(1)?;
        let mut names = aliases.query(params![device, inode])?;
        let mut observed = None;
        while let Some(entry) = names.next()? {
            let mut path = fsx::decode_lossless_path(entry.get_ref(0)?.as_str()?);
            path.push(fsx::decode_lossless_path(entry.get_ref(1)?.as_str()?));
            match fs::symlink_metadata(path) {
                Ok(m) if m.dev() as i64 == device && m.ino() as i64 == inode => {
                    observed = Some(index_metadata(
                        entry.get(2)?,
                        &fsx::metadata_snapshot(&m),
                        m.created().ok(),
                    ));
                    break;
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
                }
                _ => {}
            }
        }
        drop(names);
        if let Some(f) = observed {
            changed |= update.execute(params![
                device,
                inode,
                f.mtime(),
                f.size(),
                f.allocated_size(),
                f.activity(),
                f.link_count()
            ])? > 0;
        }
    }
    drop(keys);
    update_checks(tx)?;
    tx.execute("DELETE FROM changed_inodes", [])?;
    Ok(changed)
}

// Previous releases left orphaned FTS rows after renames. Advance a
// persistent cursor by at most one page of names per heartbeat, never per
// filesystem event. Displacements after that pass have a durable queue.
pub(super) fn sweep(tx: &Transaction<'_>, caches: &mut DbCaches) -> Result<(), String> {
    let (after, stop): (i64, i64) = tx
        .query_row(
            "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM index_meta
            WHERE key='watch_names_checked_through'),0),
            COALESCE((SELECT CAST(value AS INTEGER) FROM index_meta
            WHERE key='watch_names_backlog_end'), (SELECT COALESCE(MAX(id),0) FROM strings))",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT OR IGNORE INTO index_meta VALUES('watch_names_backlog_end',?1)",
        [stop],
    )
    .map_err(|e| e.to_string())?;
    if after < stop {
        let end = after.saturating_add(4096).min(stop);
        let deleted = tx
            .execute(
                "DELETE FROM strings WHERE id>?1 AND id<=?2 AND NOT EXISTS
            (SELECT 1 FROM entries WHERE name_id=strings.id)",
                params![after, end],
            )
            .map_err(|e| e.to_string())?;
        if deleted > 0 {
            caches.names.clear();
        }
        tx.execute(
            "INSERT OR REPLACE INTO index_meta VALUES('watch_names_checked_through',?1)",
            [end],
        )
        .map_err(|e| e.to_string())?;
    }
    collect(tx, caches)
}

pub(super) fn collect(tx: &Transaction<'_>, caches: &mut DbCaches) -> Result<(), String> {
    // Drain a bounded number of candidates per batch/heartbeat. Other
    // writers may still reference a string, so test membership in SQL.
    let deleted = tx.prepare_cached(
        "DELETE FROM strings WHERE id IN (SELECT id FROM displaced_names ORDER BY id LIMIT 4096)
         AND NOT EXISTS (SELECT 1 FROM entries WHERE name_id=strings.id)")
        .and_then(|mut s| s.execute([])).map_err(|e|e.to_string())?;
    tx.prepare_cached("DELETE FROM displaced_names WHERE id IN (SELECT id FROM displaced_names ORDER BY id LIMIT 4096)")
        .and_then(|mut s| s.execute([])).map_err(|e|e.to_string())?;
    if deleted != 0 {
        caches.names.clear();
    }
    Ok(())
}

pub(super) fn finish(
    tx: &Transaction<'_>,
    caches: &mut DbCaches,
    subtree: bool,
) -> Result<(), String> {
    let aliases = repair_aliases(tx).map_err(|e| e.to_string())?;
    if aliases || subtree {
        // Reconciliation and hardlinks can affect more than one root.
        tx.execute(
            "DELETE FROM index_meta WHERE key GLOB 'root_fingerprint_v2:*'",
            [],
        )
        .map_err(|e| e.to_string())?;
    }
    collect(tx, caches)
}
