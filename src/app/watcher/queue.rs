use super::*;

#[derive(Clone)]
pub(super) struct EventSender {
    pub(super) inner: Sender<FsEvent>,
    pub(super) pending_modifies: Arc<Mutex<HashSet<PathBuf>>>,
    pub(super) snapshot_budget: Arc<SnapshotBudget>,
}

pub(super) struct EventReceiver {
    pub(super) inner: Receiver<FsEvent>,
    pub(super) pending_modifies: Arc<Mutex<HashSet<PathBuf>>>,
}

pub(super) fn event_queue(capacity: usize) -> (EventSender, EventReceiver) {
    let (sender, receiver) = bounded(capacity);
    let pending_modifies = Arc::new(Mutex::new(HashSet::new()));
    (
        EventSender {
            inner: sender,
            pending_modifies: Arc::clone(&pending_modifies),
            snapshot_budget: SnapshotBudget::new(WATCH_QUEUED_SNAPSHOT_BYTES),
        },
        EventReceiver {
            inner: receiver,
            pending_modifies,
        },
    )
}

impl EventSender {
    pub(super) fn send(&self, mut event: FsEvent) -> Result<(), ()> {
        if let Some(entries) = event.scanned_entries.as_ref() {
            let bytes = entries.iter().fold(
                entries
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ScannedIndexEntry>()),
                |bytes, entry| bytes.saturating_add(entry.path.capacity()),
            );
            event.snapshot_lease = self.snapshot_budget.reserve(bytes);
            if event.snapshot_lease.is_none() {
                // Retain the reconciliation event, not a partial snapshot.
                // Its consumer performs a fresh full subtree reconciliation.
                event.scanned_entries = None;
            }
        }
        let coalescible = event.action == Action::Upsert && event.event_kind == EVENT_MODIFY;
        if coalescible {
            let mut pending = self
                .pending_modifies
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !pending.insert(event.path.clone()) {
                return Ok(());
            }
        } else {
            // Structural and recovery events are ordering barriers. Permit a
            // later modify to enter the queue even when an older modify for
            // the same path has not been consumed yet.
            self.pending_modifies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        let path = coalescible.then(|| event.path.clone());
        match self.inner.send(event) {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Some(path) = path {
                    self.pending_modifies
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&path);
                }
                let _ = error;
                Err(())
            }
        }
    }
}

impl EventReceiver {
    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    fn mark_dequeued(&self, event: &FsEvent) {
        if event.action == Action::Upsert && event.event_kind == EVENT_MODIFY {
            self.pending_modifies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&event.path);
        }
    }

    pub(super) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<FsEvent, crossbeam_channel::RecvTimeoutError> {
        let event = self.inner.recv_timeout(timeout)?;
        self.mark_dequeued(&event);
        Ok(event)
    }

    pub(super) fn try_recv(&self) -> Result<FsEvent, crossbeam_channel::TryRecvError> {
        let event = self.inner.try_recv()?;
        self.mark_dequeued(&event);
        Ok(event)
    }
}
