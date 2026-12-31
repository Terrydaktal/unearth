mod diagnostics;
pub(crate) use diagnostics::*;
mod manifest;
pub(crate) use manifest::*;
mod schema;
pub(crate) use schema::*;

use super::*;
use std::sync::OnceLock;
pub(crate) fn snapshot_cache_dir() -> Option<PathBuf> {
    fsx::index::cache_dir().map(|dir| dir.join("snapshots"))
}

pub(crate) fn unearth_cache_dir() -> Option<PathBuf> {
    fsx::index::cache_dir()
}

fn build_unearth_internal_index_paths() -> Vec<(String, String)> {
    let Some(cache_dir) = unearth_cache_dir() else {
        return Vec::new();
    };
    let mut paths = vec![cache_dir.clone()];
    if let Ok(canonical) = cache_dir.canonicalize() {
        if canonical != cache_dir {
            paths.push(canonical);
        }
    }
    let mut internal = paths
        .into_iter()
        .map(|path| {
            let exact = normalize_index_dir(&path);
            let prefix = index_path_prefix(&exact);
            (exact, prefix)
        })
        .collect::<Vec<_>>();

    let Some(database) = index_db_path() else {
        return internal;
    };
    let mut sidecars = vec![database.clone()];
    let mut wal = database.as_os_str().to_os_string();
    wal.push("-wal");
    sidecars.push(PathBuf::from(wal));
    let mut shm = database.as_os_str().to_os_string();
    shm.push("-shm");
    sidecars.push(PathBuf::from(shm));
    if let Some(socket) = query_socket_path() {
        sidecars.push(socket);
    }
    for path in sidecars {
        let exact = fsx::encode_lossless_path(&path);
        // File paths must match exactly; using a directory-style prefix
        // would accidentally exclude unrelated names sharing a prefix.
        internal.push((exact.clone(), format!("{exact}\0")));
    }
    internal
}

pub(crate) fn unearth_internal_index_paths() -> &'static [(String, String)] {
    static PATHS: OnceLock<Vec<(String, String)>> = OnceLock::new();
    PATHS.get_or_init(build_unearth_internal_index_paths)
}

pub(crate) fn is_unearth_internal_index_path(path: &str) -> bool {
    unearth_internal_index_paths()
        .iter()
        .any(|(exact, prefix)| path == exact || path.starts_with(prefix))
}

pub(crate) fn index_db_path() -> Option<PathBuf> {
    fsx::index::database_path()
}

pub(crate) fn legacy_index_db_path() -> Option<PathBuf> {
    fsx::index::legacy_database_path()
}

pub(crate) fn query_socket_path() -> Option<PathBuf> {
    let directory = fsx::index::cache_dir()?.join("index");
    let name = if std::env::var_os("FSX_INDEX_DB").is_some() {
        let database = index_db_path()?;
        format!(
            "fsxd-{:016x}.sock",
            stable_root_hash(&fsx::encode_lossless_path(&database))
        )
    } else {
        QUERY_SOCKET_NAME.to_string()
    };
    Some(directory.join(name))
}

pub(crate) fn watch_coverage(
    conn: &Connection,
    root_key: &str,
    opts: &Options,
) -> Option<fsx::index::CoverageProof> {
    let metadata = opts.long_format
        || opts.long_extended
        || opts.sizes
        || opts.recent_limit.is_some()
        || matches!(opts.sort_field, Some(SortField::Date | SortField::Size));
    fsx::index::watch_coverage(conn, root_key, metadata)
}

pub(crate) fn index_state_path(root_key: &str, suffix: &str) -> Option<PathBuf> {
    Some(unearth_cache_dir()?.join("index").join(format!(
        "{:016x}.{}",
        stable_root_hash(root_key),
        suffix
    )))
}

pub(crate) use fsx::snapshot::{path as index_snapshot_path, stable_root_hash};

pub(crate) fn index_manifest_path(root_key: &str) -> Option<PathBuf> {
    Some(
        unearth_cache_dir()?
            .join("index")
            .join(format!("{:016x}.manifest", stable_root_hash(root_key))),
    )
}

pub(crate) fn unique_temp_tag() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{}.{}", std::process::id(), nanos)
}

pub(crate) fn sync_parent_dir(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "cache file has no parent directory".to_string())?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| e.to_string())
}

pub(crate) fn index_delta_path(root_key: &str) -> Option<PathBuf> {
    Some(
        unearth_cache_dir()?
            .join("index")
            .join(format!("{:016x}.delta", stable_root_hash(root_key))),
    )
}

pub(crate) fn path_age_at_least(path: &Path, min_age: Duration) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return true;
    };
    let Ok(modified) = metadata.modified() else {
        return true;
    };
    modified.elapsed().map(|age| age >= min_age).unwrap_or(true)
}

pub(crate) fn write_stamp(path: &Path) {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let _ = fs::create_dir_all(parent);
    }
    if File::create(path).is_ok() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
#[path = "stats_tests.rs"]
mod stats_tests;

pub(crate) fn open_index_db_writer() -> Result<Connection, String> {
    initialize_index_db()
}

pub(crate) fn open_index_db_readonly() -> Result<Connection, String> {
    open_index_db_readonly_with_timeout(Duration::from_secs(30))
}

fn open_index_db_readonly_with_timeout(timeout: Duration) -> Result<Connection, String> {
    let path = fsx::index::database_read_path()
        .ok_or_else(|| "Could not determine fsx cache dir".to_string())?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| e.to_string())?;
    deadline::configure(&conn, timeout)?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -8192;
         PRAGMA mmap_size = 268435456;",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn migrate_legacy_index(path: &Path) -> Result<(), String> {
    if path.is_file() {
        return Ok(());
    }
    let Some(legacy) = legacy_index_db_path().filter(|candidate| candidate.is_file()) else {
        return Ok(());
    };
    let parent = path
        .parent()
        .ok_or_else(|| "canonical index has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = path.with_file_name(format!(
        ".{}.migration-{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("fsx"),
        std::process::id()
    ));
    let _ = fs::remove_file(&temporary);
    let legacy_conn = Connection::open_with_flags(
        &legacy,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|error| format!("could not open legacy index {}: {error}", legacy.display()))?;
    legacy_conn
        .execute("VACUUM INTO ?1", [&temporary.to_string_lossy().to_string()])
        .map_err(|error| format!("could not snapshot legacy index: {error}"))?;
    drop(legacy_conn);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    drop(file);
    fs::rename(&temporary, path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!(
            "could not publish migrated index {}: {error}",
            path.display()
        )
    })?;
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync migrated index directory: {error}"))?;
    Ok(())
}

pub(crate) fn open_index_db_for_search() -> Result<Connection, String> {
    if let Ok(conn) = open_index_db_readonly() {
        if conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
            .is_ok_and(|version| version >= INDEX_SCHEMA_VERSION)
        {
            return Ok(conn);
        }
    }
    initialize_index_db()?;
    open_index_db_readonly()
}

pub(crate) fn index_search_is_ready(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM index_meta WHERE key = 'fts_trigram_v1'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .unwrap_or(false)
}
