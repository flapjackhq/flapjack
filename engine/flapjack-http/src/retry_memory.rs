//! Charge live captures independently; expiry owns cleanup even without more saves.
use super::*;
use std::sync::atomic::Ordering;

impl Runtime {
    pub(super) fn prune_pending(&mut self) {
        self.ledger.prune();
        let now = now_ms();
        self.pending
            .retain(|_, capture| capture.record.expires > now);
        let active: std::collections::HashSet<_> = self
            .ledger
            .entries
            .values()
            .map(|(_, record)| record.index.as_str())
            .chain(
                self.pending
                    .values()
                    .map(|capture| capture.record.index.as_str()),
            )
            .collect();
        let deadlines = &self.epoch_deadlines;
        self.epochs.retain(|index, _| {
            active.contains(index.as_str())
                || deadlines.get(index).is_some_and(|expires| *expires > now)
        });
        let epochs = &self.epochs;
        self.epoch_deadlines
            .retain(|index, _| epochs.contains_key(index));
        self.pending_bytes = self
            .pending
            .values()
            .map(|capture| capture.record.cost())
            .sum();
        self.epoch_bytes = self.epochs.keys().map(|index| 256 + 4 * index.len()).sum();
        self.prune_after = now.saturating_add(1000);
    }
    pub(super) fn expire_if_due(&mut self) {
        if now_ms() >= self.prune_after {
            self.prune_pending();
        }
    }
    pub(super) fn bytes(&self) -> usize {
        self.ledger
            .bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(self.epoch_bytes)
    }
    pub(super) fn remove_pending(&mut self, key: &str) {
        if let Some(capture) = self.pending.remove(key) {
            self.pending_bytes = self.pending_bytes.saturating_sub(capture.record.cost());
        }
    }
    pub(super) fn remember_epoch(&mut self, index: &str, epoch: Epoch) -> bool {
        if !self.epochs.contains_key(index) {
            let cost = 256 + 4 * index.len();
            if self.epochs.len() >= MAX_ENTRIES || self.bytes().saturating_add(cost) > MAX_BYTES {
                return false;
            }
            self.epoch_bytes += cost;
        }
        self.epochs.insert(index.to_owned(), epoch);
        self.epoch_deadlines
            .insert(index.to_owned(), now_ms().saturating_add(RETENTION_MS));
        true
    }
    pub(super) fn merge_loaded(
        &mut self,
        index: &str,
        key: &str,
        epoch: Epoch,
        evicted: bool,
        loaded: Ledger,
    ) -> bool {
        // Existing captures remain charged and keep their once-only accounting token.
        if self.bytes().saturating_add(loaded.bytes) > MAX_BYTES {
            return false;
        }
        let changed = self.epochs.get(index) != Some(&epoch);
        self.ledger.entries.retain(|key, (_, record)| {
            record.index != index || (!changed && self.pending.contains_key(key))
        });
        self.pending.retain(|key, capture| {
            let keep =
                !changed || capture.record.index != index || loaded.entries.contains_key(key);
            if !keep {
                capture.invalidate();
            }
            keep
        });
        if evicted {
            self.ledger.entries.remove(key);
            if !loaded.entries.contains_key(key) {
                self.remove_pending(key);
            }
        }
        self.ledger.prune();
        self.ledger.progress.extend(loaded.progress);
        self.ledger.prune();
        if self.ledger.bytes > MAX_BYTES {
            return false;
        }
        for (_, (seq, record)) in loaded.entries {
            if self.ledger.insert(seq, record).is_err() {
                return false;
            }
        }
        self.prune_pending();
        self.bytes() <= MAX_BYTES && self.remember_epoch(index, epoch)
    }
    pub(super) fn capture_fits(&self, record: &Record) -> bool {
        let old_record = self
            .ledger
            .entries
            .get(&record.key)
            .map_or(0, |(_, old)| old.cost());
        let old_capture = self
            .pending
            .get(&record.key)
            .map_or(0, |old| old.record.cost());
        self.bytes()
            .saturating_sub(old_record)
            .saturating_sub(old_capture)
            .saturating_add(record.cost().saturating_mul(2))
            <= MAX_BYTES
    }
    pub(super) fn retain_capture(&mut self, capture: Arc<Capture>) -> bool {
        self.expire_if_due();
        if !self.capture_fits(&capture.record) {
            self.prune_pending();
            if !self.capture_fits(&capture.record) {
                return false;
            }
        }
        if self.ledger.insert(0, capture.record.clone()).is_err() {
            return false;
        }
        self.remove_pending(&capture.record.key);
        self.pending_bytes += capture.record.cost();
        self.pending.insert(capture.record.key.clone(), capture);
        true
    }
}
impl Durable {
    pub(super) fn maintain(owner: &Arc<Cache>) {
        if owner.1.pruning.swap(true, Ordering::AcqRel) {
            return;
        }
        let owner = Arc::downgrade(owner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(owner) = owner.upgrade() else {
                    break;
                };
                let mut runtime = owner.1.state.lock().unwrap();
                runtime.prune_pending();
                if runtime.pending.is_empty() && runtime.epochs.is_empty() {
                    // Clear under the state lock: a later admission starts a
                    // new owner only after its capture is represented in the cache.
                    owner.1.pruning.store(false, Ordering::Release);
                    break;
                }
            }
        });
    }
}
