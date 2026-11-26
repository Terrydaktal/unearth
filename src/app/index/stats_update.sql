-- Retain legacy names/markers so older writers do not reinstall duplicate triggers.
DROP TRIGGER IF EXISTS entries_stats_ai;
DROP TRIGGER IF EXISTS entries_stats_ad;
DROP TRIGGER IF EXISTS entries_stats_au;
DROP TRIGGER IF EXISTS entries_stats_au_delta_v2;
DROP TRIGGER IF EXISTS entries_stats_au_move_v2;

CREATE TRIGGER entries_stats_ai AFTER INSERT ON entries BEGIN
    INSERT INTO dir_stats(dir_id, allocated_size, files, dirs, missing_sizes,
                          missing_hardlink_metadata, logical_size, logical_files,
                          missing_logical_sizes, logical_overflow)
    VALUES (new.dir_id, COALESCE(new.allocated_size, 0), new.kind <> 1, new.kind = 1,
            new.allocated_size IS NULL, new.link_count IS NULL,
            CASE WHEN new.kind = 0 THEN COALESCE(new.size, 0) ELSE 0 END, new.kind = 0, new.kind = 0 AND new.size IS NULL, 0)
    ON CONFLICT(dir_id) DO UPDATE SET
        allocated_size = dir_stats.allocated_size + excluded.allocated_size,
        files = dir_stats.files + excluded.files,
        dirs = dir_stats.dirs + excluded.dirs,
        missing_sizes = dir_stats.missing_sizes + excluded.missing_sizes,
        missing_hardlink_metadata = dir_stats.missing_hardlink_metadata + excluded.missing_hardlink_metadata,
        logical_files = dir_stats.logical_files + excluded.logical_files,
        missing_logical_sizes = dir_stats.missing_logical_sizes + excluded.missing_logical_sizes,
        logical_size = CASE WHEN dir_stats.logical_overflow OR typeof(dir_stats.logical_size + excluded.logical_size) <> 'integer' THEN 0 ELSE dir_stats.logical_size + excluded.logical_size END,
        logical_overflow = dir_stats.logical_overflow OR typeof(dir_stats.logical_size + excluded.logical_size) <> 'integer';
END;

CREATE TRIGGER entries_stats_ad AFTER DELETE ON entries BEGIN
    UPDATE dir_stats SET
        allocated_size = allocated_size - COALESCE(old.allocated_size, 0),
        files = files - (old.kind <> 1),
        dirs = dirs - (old.kind = 1),
        missing_sizes = missing_sizes - (old.allocated_size IS NULL),
        missing_hardlink_metadata = missing_hardlink_metadata - (old.link_count IS NULL),
        logical_files = logical_files - (old.kind = 0),
        missing_logical_sizes = missing_logical_sizes - (old.kind = 0 AND old.size IS NULL),
        logical_size = CASE WHEN logical_overflow OR typeof(logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END) <> 'integer' THEN 0 ELSE logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END END,
        logical_overflow = logical_overflow OR typeof(logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END) <> 'integer'
    WHERE dir_id = old.dir_id;
END;

CREATE TRIGGER entries_stats_au
AFTER UPDATE OF dir_id, kind, allocated_size, link_count, size ON entries
WHEN new.dir_id = old.dir_id AND (
    new.kind IS NOT old.kind OR new.allocated_size IS NOT old.allocated_size
    OR (new.link_count IS NULL) != (old.link_count IS NULL)
    OR (new.size IS NOT old.size AND (new.kind = 0 OR old.kind = 0))
) BEGIN -- fsx-net-delta-v2 fsx-logical-stats-v1
    UPDATE dir_stats SET
        allocated_size = allocated_size + COALESCE(new.allocated_size, 0) - COALESCE(old.allocated_size, 0),
        files = files + (new.kind <> 1) - (old.kind <> 1),
        dirs = dirs + (new.kind = 1) - (old.kind = 1),
        missing_sizes = missing_sizes + (new.allocated_size IS NULL) - (old.allocated_size IS NULL),
        missing_hardlink_metadata = missing_hardlink_metadata + (new.link_count IS NULL) - (old.link_count IS NULL),
        logical_files = logical_files + (new.kind = 0) - (old.kind = 0),
        missing_logical_sizes = missing_logical_sizes + (new.kind = 0 AND new.size IS NULL) - (old.kind = 0 AND old.size IS NULL),
        logical_size = CASE WHEN logical_overflow OR typeof(logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END + CASE WHEN new.kind = 0 THEN COALESCE(new.size, 0) ELSE 0 END) <> 'integer' THEN 0 ELSE logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END + CASE WHEN new.kind = 0 THEN COALESCE(new.size, 0) ELSE 0 END END,
        logical_overflow = logical_overflow OR typeof(logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END + CASE WHEN new.kind = 0 THEN COALESCE(new.size, 0) ELSE 0 END) <> 'integer'
    WHERE dir_id = new.dir_id;
END;

CREATE TRIGGER entries_stats_au_move_v2
AFTER UPDATE OF dir_id ON entries WHEN new.dir_id != old.dir_id BEGIN
    UPDATE dir_stats SET
        allocated_size = allocated_size - COALESCE(old.allocated_size, 0),
        files = files - (old.kind <> 1),
        dirs = dirs - (old.kind = 1),
        missing_sizes = missing_sizes - (old.allocated_size IS NULL),
        missing_hardlink_metadata = missing_hardlink_metadata - (old.link_count IS NULL),
        logical_files = logical_files - (old.kind = 0),
        missing_logical_sizes = missing_logical_sizes - (old.kind = 0 AND old.size IS NULL),
        logical_size = CASE WHEN logical_overflow OR typeof(logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END) <> 'integer' THEN 0 ELSE logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END END,
        logical_overflow = logical_overflow OR typeof(logical_size - CASE WHEN old.kind = 0 THEN COALESCE(old.size, 0) ELSE 0 END) <> 'integer'
    WHERE dir_id = old.dir_id;
    INSERT INTO dir_stats(dir_id, allocated_size, files, dirs, missing_sizes,
                          missing_hardlink_metadata, logical_size, logical_files,
                          missing_logical_sizes, logical_overflow)
    VALUES (new.dir_id, COALESCE(new.allocated_size, 0), new.kind <> 1, new.kind = 1,
            new.allocated_size IS NULL, new.link_count IS NULL,
            CASE WHEN new.kind = 0 THEN COALESCE(new.size, 0) ELSE 0 END, new.kind = 0, new.kind = 0 AND new.size IS NULL, 0)
    ON CONFLICT(dir_id) DO UPDATE SET
        allocated_size = dir_stats.allocated_size + excluded.allocated_size,
        files = dir_stats.files + excluded.files,
        dirs = dir_stats.dirs + excluded.dirs,
        missing_sizes = dir_stats.missing_sizes + excluded.missing_sizes,
        missing_hardlink_metadata = dir_stats.missing_hardlink_metadata + excluded.missing_hardlink_metadata,
        logical_files = dir_stats.logical_files + excluded.logical_files,
        missing_logical_sizes = dir_stats.missing_logical_sizes + excluded.missing_logical_sizes,
        logical_size = CASE WHEN dir_stats.logical_overflow OR typeof(dir_stats.logical_size + excluded.logical_size) <> 'integer' THEN 0 ELSE dir_stats.logical_size + excluded.logical_size END,
        logical_overflow = dir_stats.logical_overflow OR typeof(dir_stats.logical_size + excluded.logical_size) <> 'integer';
END;
