use super::*;

pub(super) struct DbCaches {
    pub(super) data_version: Option<i64>,
    pub(super) dirs: ClockCache<i64>,
    pub(super) names: ClockCache<i64>,
    pub(super) actors: ClockCache<CachedActor>,
}

#[derive(Clone, Copy)]
pub(super) struct CachedActor {
    pub(super) id: i64,
    pub(super) last_seen: i64,
}

impl DbCaches {
    // Interned names and directory IDs may be reclaimed by another writer.
    // Check after BEGIN IMMEDIATE so IDs cannot be recycled under this batch.
    pub(super) fn validate(&mut self, tx: &Transaction<'_>) -> Result<(), String> {
        let version = tx
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .map_err(|e| e.to_string())?;
        if self
            .data_version
            .replace(version)
            .is_some_and(|v| v != version)
        {
            self.clear();
        }
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.dirs.clear();
        self.names.clear();
        self.actors.clear();
    }

    pub(super) fn insert_actor(&mut self, key: String, actor: CachedActor) {
        self.actors.insert(key, actor);
    }

    pub(super) fn invalidate_dirs_below(&mut self, path: &str) {
        let prefix = if path == "/" {
            "/".to_string()
        } else {
            format!("{path}/")
        };
        self.dirs
            .retain(|key| key != path && !key.starts_with(&prefix));
    }
}

impl Default for DbCaches {
    fn default() -> Self {
        Self {
            data_version: None,
            dirs: ClockCache::new(LIVE_ID_CACHE_CAPACITY),
            names: ClockCache::new(LIVE_ID_CACHE_CAPACITY),
            actors: ClockCache::new(LIVE_ID_CACHE_CAPACITY),
        }
    }
}

pub(super) struct ClockCache<V> {
    pub(super) capacity: usize,
    pub(super) entries: HashMap<Arc<str>, (V, bool)>,
    pub(super) clock: VecDeque<Arc<str>>,
}

impl<V> ClockCache<V> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            clock: VecDeque::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.clock.clear();
    }

    pub(super) fn get(&mut self, key: &str) -> Option<&V> {
        let (value, referenced) = self.entries.get_mut(key)?;
        *referenced = true;
        Some(value)
    }

    pub(super) fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        let (value, referenced) = self.entries.get_mut(key)?;
        *referenced = true;
        Some(value)
    }

    pub(super) fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    pub(super) fn insert(&mut self, key: String, value: V) {
        if let Some((current, referenced)) = self.entries.get_mut(key.as_str()) {
            *current = value;
            *referenced = true;
            return;
        }
        while self.entries.len() >= self.capacity.max(1) {
            let Some(candidate) = self.clock.pop_front() else {
                break;
            };
            let referenced = self
                .entries
                .get(&candidate)
                .is_some_and(|(_, referenced)| *referenced);
            if referenced {
                if let Some((_, referenced)) = self.entries.get_mut(&candidate) {
                    *referenced = false;
                }
                self.clock.push_back(candidate);
            } else {
                self.entries.remove(&candidate);
            }
        }
        let key = Arc::<str>::from(key);
        self.clock.push_back(Arc::clone(&key));
        self.entries.insert(key, (value, true));
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|key, _| keep(key));
        self.clock.retain(|key| self.entries.contains_key(key));
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}
