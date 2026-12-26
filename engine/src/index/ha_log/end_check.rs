//! Runtime evidence of a full end check, separate from a cheap waiting miss.
use super::*;
use std::time::Instant;

pub(super) const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);

pub(super) struct EndCheck {
    last_full: Option<Instant>,
    last_object: Instant,
    confirmed_at_ms: Option<i64>,
}

impl Default for EndCheck {
    fn default() -> Self {
        Self {
            last_full: None,
            last_object: Instant::now(),
            confirmed_at_ms: None,
        }
    }
}

impl EndCheck {
    fn full_due(&self, now: Instant) -> bool {
        self.last_full
            .is_none_or(|checked| now.duration_since(checked) >= MAINTENANCE_INTERVAL)
    }

    fn interval(&self, now: Instant, active_interval: Duration) -> Duration {
        if now.duration_since(self.last_object) < MAINTENANCE_INTERVAL {
            active_interval
        } else {
            Duration::from_secs(10).max(active_interval)
        }
    }

    fn observe(&mut self, result: &Result<Option<NextLogObject>>, now: Instant, wall_ms: i64) {
        match result {
            Ok(Some(NextLogObject::End)) => {
                self.last_full = Some(now);
                self.confirmed_at_ms = Some(wall_ms);
            }
            Ok(Some(NextLogObject::Object(_))) => self.last_object = now,
            Ok(None) => {} // A cheap 404 is neither End nor a new confirmation.
            Ok(Some(NextLogObject::Hole | NextLogObject::RestoreRequired(_))) | Err(_) => {
                self.invalidate();
            }
        }
    }

    fn invalidate(&mut self) {
        self.last_full = None;
        self.confirmed_at_ms = None;
    }
}

impl IndexUpload {
    pub(super) fn full_check_due(&self) -> bool {
        self.end_check.lock().unwrap().full_due(Instant::now())
    }

    /// Publish the original full-check time only after its prefix commits.
    pub(super) fn confirm_applied_end(&self, checked: Instant, at_ms: i64) {
        self.end_check
            .lock()
            .unwrap()
            .observe(&Ok(Some(NextLogObject::End)), checked, at_ms);
    }

    pub(super) fn end_confirmed_at_ms(&self) -> Option<i64> {
        self.end_check.lock().unwrap().confirmed_at_ms
    }

    pub(super) fn invalidate_end(&self) {
        self.end_check.lock().unwrap().invalidate();
    }

    pub(super) fn note_object(&self) {
        self.end_check.lock().unwrap().last_object = Instant::now();
    }

    pub(super) fn poll_interval(&self, config: &HaLogConfig) -> Duration {
        self.end_check
            .lock()
            .unwrap()
            .interval(Instant::now(), config.poll_interval)
    }

    pub(super) async fn probe_read_frontier(
        &self,
        config: &HaLogConfig,
        tenant: &str,
        journal: &Journal,
    ) -> Result<Option<NextLogObject>> {
        let result = config
            .next_read_log_object(tenant, &journal.identity, &journal.cursor)
            .await
            .map(Some);
        self.record_probe(&result);
        result
    }

    /// None is a cheap miss, deliberately distinct from authoritative End.
    /// Promotion always forces the full rule 9 operation. Runtime evidence is
    /// reset on every process start and is never restored from a journal.
    pub(super) async fn probe_next(
        &self,
        config: &HaLogConfig,
        tenant: &str,
        journal: &Journal,
        force_full: bool,
    ) -> Result<Option<NextLogObject>> {
        let result = self.read_next(config, tenant, journal, force_full).await;
        self.record_probe(&result);
        result
    }

    // Read-only: running observers publish evidence only after revalidation.
    pub(super) async fn read_next(
        &self,
        config: &HaLogConfig,
        tenant: &str,
        journal: &Journal,
        force_full: bool,
    ) -> Result<Option<NextLogObject>> {
        if force_full || self.full_check_due() {
            config
                .next_log_object(tenant, &journal.identity, &journal.cursor)
                .await
                .map(Some)
        } else {
            let next = journal
                .cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?;
            config
                .get(&log_key(&journal.identity, next))
                .await
                .map(|bytes| bytes.map(NextLogObject::Object))
        }
    }

    pub(super) fn record_probe(&self, result: &Result<Option<NextLogObject>>) {
        self.end_check.lock().unwrap().observe(
            result,
            Instant::now(),
            chrono::Utc::now().timestamp_millis(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice3_end_check_clock_separates_activity_full_checks_and_cheap_misses() {
        let start = Instant::now();
        let mut check = EndCheck {
            last_object: start,
            ..EndCheck::default()
        };
        assert!(check.full_due(start));
        check.observe(&Ok(Some(NextLogObject::End)), start, 1000);
        assert_eq!(
            check.interval(start, Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        check.observe(&Ok(None), start + Duration::from_secs(59), 60000);
        assert_eq!(check.confirmed_at_ms, Some(1000));
        assert!(!check.full_due(start + Duration::from_secs(59)));
        assert!(check.full_due(start + Duration::from_secs(60)));
        assert_eq!(
            check.interval(start + Duration::from_secs(60), Duration::from_secs(2)),
            Duration::from_secs(10)
        );
        check.observe(
            &Ok(Some(NextLogObject::Object(vec![]))),
            start + Duration::from_secs(61),
            62000,
        );
        assert_eq!(
            check.interval(start + Duration::from_secs(61), Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        assert_eq!(check.confirmed_at_ms, Some(1000));
        assert!(
            check.full_due(start + Duration::from_secs(61)),
            "activity postponed maintenance"
        );
        check.observe(
            &Ok(Some(NextLogObject::Hole)),
            start + Duration::from_secs(62),
            63000,
        );
        assert_eq!(check.confirmed_at_ms, None);
        assert!(check.full_due(start + Duration::from_secs(62)));
        check.observe(
            &Ok(Some(NextLogObject::End)),
            start + Duration::from_secs(63),
            64000,
        );
        check.observe(
            &Err(invalid("read unavailable")),
            start + Duration::from_secs(64),
            65000,
        );
        assert_eq!(check.confirmed_at_ms, None);
        assert!(check.full_due(start + Duration::from_secs(64)));
        check.observe(
            &Ok(Some(NextLogObject::End)),
            start + Duration::from_secs(65),
            66000,
        );
        let note = SnapshotNote {
            format: 1,
            tenant_id: "docs".into(),
            index_identity: "identity".into(),
            cursor: Cursor::default(),
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: 0,
            writer_id: String::new(),
        };
        check.observe(
            &Ok(Some(NextLogObject::RestoreRequired(note))),
            start + Duration::from_secs(66),
            67000,
        );
        assert_eq!(check.confirmed_at_ms, None);
        assert!(check.full_due(start + Duration::from_secs(66)));
    }
}
