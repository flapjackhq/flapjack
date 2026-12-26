//! Fresh, generation-bound absence proofs, driven by the existing follower.
use super::*;
use tokio::sync::Notify;
use tokio::time::Instant;

const MISS_BUDGET: Duration = Duration::from_millis(100);
pub(super) const FAILURE_LOG_INTERVAL_MS: u64 = 5_000;

#[derive(Default)]
struct FailureWindow {
    next: Option<Instant>,
    failures: u64,
}

#[derive(Default)]
pub(super) struct ReadFrontier {
    pub(super) requested: AtomicU64,
    settled: AtomicU64,
    verified: AtomicU64,
    applying: std::sync::atomic::AtomicBool,
    pub(super) request_wake: Notify,
    #[cfg(any(test, feature = "fault-injection"))]
    requested_changed_for_test: Notify,
    changed: Notify,
    failure_window: std::sync::Mutex<FailureWindow>,
    #[cfg(test)]
    pub(super) after_fresh_end: std::sync::Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl ReadFrontier {
    pub(super) fn failure_warning(&self) -> Option<u64> {
        let now = Instant::now();
        let mut window = self.failure_window.lock().unwrap();
        window.failures = window.failures.saturating_add(1);
        if window.next.is_some_and(|next| now < next) {
            return None;
        }
        window.next = Some(now + Duration::from_millis(FAILURE_LOG_INTERVAL_MS));
        Some(std::mem::take(&mut window.failures))
    }

    pub(super) fn pending(&self) -> Option<u64> {
        let requested = self.requested.load(Ordering::Acquire);
        (requested > self.settled.load(Ordering::Acquire)).then_some(requested)
    }

    pub(super) fn request(&self) -> Option<u64> {
        let old = self
            .requested
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .ok()?;
        self.request_wake.notify_one();
        #[cfg(any(test, feature = "fault-injection"))]
        self.requested_changed_for_test.notify_waiters();
        Some(old + 1)
    }

    // Every successful settle uses the epoch its tick captured BEFORE probing.
    // verified>=a waiter's epoch therefore means a probe STARTED after that
    // waiter enqueued. A starved waiter may accept a later cohort's End after
    // its earlier cohort failed, inside its unchanged deadline; it retries nothing.
    pub(super) fn settle(&self, epoch: u64, verified: bool) {
        if verified {
            self.verified.fetch_max(epoch, Ordering::Release);
        }
        self.settled.fetch_max(epoch, Ordering::Release);
        self.changed.notify_waiters();
    }

    fn covers(&self, epoch: u64) -> bool {
        self.verified.load(Ordering::Acquire) >= epoch
    }

    pub(super) fn apply_started(&self) -> PendingApply<'_> {
        self.applying.store(true, Ordering::Release);
        self.changed.notify_waiters();
        PendingApply(self)
    }

    pub(super) fn fail_pending(&self) {
        if let Some(epoch) = self.pending() {
            self.settle(epoch, false);
        }
    }

    #[cfg(test)]
    pub(super) async fn after_end(&self) {
        let hook = self.after_fresh_end.lock().unwrap().take();
        if let Some((arrived, release)) = hook {
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            arrived.notify_one();
            released.await;
        }
    }
}

pub(super) struct PendingApply<'a>(&'a ReadFrontier);

impl Drop for PendingApply<'_> {
    fn drop(&mut self) {
        self.0.applying.store(false, Ordering::Release);
        self.0.changed.notify_waiters();
    }
}

/// An absence proof is only reusable inside the request that awaited it.
/// Callers must re-read their record and recheck this generation before replying.
pub struct ReadFrontierProof {
    context: HaIndexContext,
    tenant: String,
    deadline: Instant,
}

/// Pending task knowledge never authorizes object absence or task publication.
pub enum TaskReadFrontier {
    Pending,
    End(ReadFrontierProof),
    Writer,
}

/// Local writer admission and leadership captured BEFORE a record lookup.
/// This carries no follower deadline and grants no write or lease authority.
pub struct WriterReadProof {
    context: HaIndexContext,
    tenant: String,
    leadership: Leadership,
}

impl WriterReadProof {
    pub fn check(&self, log: &HaLog) -> Result<()> {
        self.context.check_current(log)?;
        log.admit(&self.tenant)?;
        // Promotion publishes this identity before reopening writer admission.
        // A later promotion cannot bless a lookup from the preceding role.
        let positions = self.context.upload.last_confirmed.lock().unwrap();
        if positions
            .back()
            .is_none_or(|p| p.leadership != self.leadership)
        {
            return Err(unavailable(&self.tenant));
        }
        self.context.check_current(log)
    }
}

fn unavailable(tenant: &str) -> FlapjackError {
    FlapjackError::IndexPaused(format!("{tenant}: read frontier is not yet verified"))
}

impl ReadFrontierProof {
    #[cfg(test)]
    pub(super) fn deadline_for_test(&self) -> Instant {
        self.deadline
    }

    pub fn check(&self, log: &HaLog) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(unavailable(&self.tenant));
        }
        self.check_current(log)
    }

    /// Replay may have completed since a negative history read. Accept only
    /// a complete task in this original registration, covered by both cursors.
    /// The miss budget is spent: contention, eviction or uncertainty refuses.
    pub fn try_resident_task_sequence(
        &self,
        log: &HaLog,
        manager: &IndexManager,
        number: &str,
    ) -> Option<u64> {
        let task = manager.try_resident_ha_task(&self.tenant, number)?;
        let rows = task.committed_oplog_seqs.as_deref()?;
        let sequence = *rows.last()?;
        let upload = &self.context.upload;
        if task.ha_registration_generation != Some(upload.generation)
            || rows.len() != task_numbers::expected_rows(&task)
            || sequence == 0
            || sequence > upload.applied.load(Ordering::Acquire)
            || sequence > upload.confirmed.load(Ordering::Acquire)
        {
            return None;
        }

        // As in check_current, but take neither lock if it would wait.
        let indexes = log.indexes.try_read().ok()?;
        let held = upload.held.try_lock().ok()?;
        (Arc::ptr_eq(indexes.get(&self.tenant)?, upload)
            && !self.context.stopped()
            && upload.ready.load(Ordering::Acquire)
            && !upload.retired.load(Ordering::Acquire)
            && held.is_none())
        .then_some(sequence)
    }

    /// Positive task history needs the same live registration checks, without
    /// reusing an absence deadline to invalidate an already-proven record.
    pub fn check_current(&self, log: &HaLog) -> Result<()> {
        let upload = &self.context.upload;
        if self.context.check_current(log).is_err()
            || !upload.ready.load(Ordering::Acquire)
            || upload.retired.load(Ordering::Acquire)
            || upload.held.lock().unwrap().is_some()
        {
            return Err(unavailable(&self.tenant));
        }
        Ok(())
    }
}

impl HaLog {
    /// Test-only phase barrier: observe native enqueue without polling or a
    /// timed hold. This observer never consumes the uploader's wake event.
    #[cfg(any(test, feature = "fault-injection"))]
    pub async fn wait_read_frontier_requested_for_test(
        &self,
        tenant: &str,
        minimum: u64,
    ) -> Result<()> {
        let context = self
            .index_context(tenant)
            .ok_or_else(|| unavailable(tenant))?;
        let frontier = &context.upload.read_frontier;
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let changed = frontier.requested_changed_for_test.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            context.check_current(self)?;
            if frontier.requested.load(Ordering::Acquire) >= minimum {
                return Ok(());
            }
            tokio::time::timeout_at(deadline, changed)
                .await
                .map_err(|_| unavailable(tenant))?;
        }
    }

    /// Validated replay is currently applying on this exact registration.
    /// This justifies notPublished only, never404 or task publication.
    pub fn task_apply_pending(&self, tenant: &str) -> bool {
        self.index_context(tenant).is_some_and(|context| {
            context.check_current(self).is_ok()
                && context.upload.ready.load(Ordering::Acquire)
                && context.upload.held.lock().unwrap().is_none()
                && context
                    .upload
                    .read_frontier
                    .applying
                    .load(Ordering::Acquire)
        })
    }

    /// Prefer a completed task when the already-running native APPLY finishes
    /// inside the caller's original budget. Timeout permits pending only.
    pub async fn wait_task_apply(&self, tenant: &str, deadline: Instant) -> bool {
        let Some(context) = self.index_context(tenant) else {
            return false;
        };
        loop {
            let changed = context.upload.read_frontier.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if context.check_current(self).is_err() {
                return false;
            }
            if !context
                .upload
                .read_frontier
                .applying
                .load(Ordering::Acquire)
            {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return false;
            }
        }
    }

    /// Memory-only snapshot; stable writer lookups need no remote proof.
    pub fn writer_read_proof(&self, tenant: &str) -> Option<WriterReadProof> {
        let context = self.index_context(tenant)?;
        self.admit(tenant).ok()?;
        let leadership = context
            .upload
            .last_confirmed
            .lock()
            .unwrap()
            .back()?
            .leadership
            .clone();
        let proof = WriterReadProof {
            context,
            tenant: tenant.into(),
            leadership,
        };
        proof.check(self).ok()?;
        Some(proof)
    }

    /// Bind a history lookup to its original registration, even if a delayed
    /// positive result is handled after that registration has been replaced.
    pub fn task_history_read_proof(
        &self,
        tenant: &str,
        deadline: Instant,
    ) -> Option<ReadFrontierProof> {
        Some(ReadFrontierProof {
            context: self.index_context(tenant)?,
            tenant: tenant.into(),
            deadline,
        })
    }

    pub fn read_miss_deadline() -> Instant {
        Instant::now() + MISS_BUDGET
    }

    /// A timed-out HTTP waiter never owns or cancels native replay work.
    /// No follower proof is needed on an admitted writer or unregistered index.
    pub async fn read_miss_frontier(
        &self,
        tenant: &str,
        deadline: Instant,
    ) -> Result<Option<ReadFrontierProof>> {
        match self.read_frontier(tenant, deadline, false).await? {
            TaskReadFrontier::End(proof) => Ok(Some(proof)),
            TaskReadFrontier::Writer => Ok(None),
            TaskReadFrontier::Pending => Err(unavailable(tenant)),
        }
    }

    /// Pending is not an absence claim: a validated fresh replay group may
    /// leave the task notPublished while native APPLY continues independently.
    pub async fn read_task_frontier(
        &self,
        tenant: &str,
        deadline: Instant,
    ) -> Result<TaskReadFrontier> {
        self.read_frontier(tenant, deadline, true).await
    }

    async fn read_frontier(
        &self,
        tenant: &str,
        deadline: Instant,
        allow_pending: bool,
    ) -> Result<TaskReadFrontier> {
        let Some(context) = self.index_context(tenant) else {
            // An unresolved/unregistered task scope has always answered
            // notPublished. It claims neither absence nor writer authority.
            return Ok(if allow_pending {
                TaskReadFrontier::Pending
            } else {
                TaskReadFrontier::Writer
            });
        };
        if self.admit(tenant).is_ok() {
            return Ok(TaskReadFrontier::Writer);
        }
        let proof = ReadFrontierProof {
            context,
            tenant: tenant.into(),
            deadline,
        };
        proof.check(self)?;
        if allow_pending && self.task_apply_pending(tenant) {
            return Ok(TaskReadFrontier::Pending);
        }
        let upload = Arc::clone(&proof.context.upload);
        let journal = tokio::time::timeout_at(deadline, upload.journal.lock())
            .await
            .map_err(|_| unavailable(tenant))?;
        proof.check(self)?;
        if journal.role != Role::Follower
            || journal.pending.is_some()
            || journal.pending_wire.is_some()
            || journal.promotion_intent.is_some()
        {
            return Err(unavailable(tenant));
        }
        // Enqueue under the role lock: promotion cannot leave a request stranded.
        let epoch = upload
            .read_frontier
            .request()
            .ok_or_else(|| unavailable(tenant))?;
        drop(journal);
        loop {
            let changed = upload.read_frontier.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            proof.check(self)?;
            // A later cohort may cover this waiter, even after an earlier failure:
            // its tick captured requested>=epoch BEFORE starting its fresh probe.
            // An epoch captured before this waiter's increment cannot cover it.
            if upload.read_frontier.covers(epoch) {
                return Ok(TaskReadFrontier::End(proof));
            }
            if upload.read_frontier.settled.load(Ordering::Acquire) >= epoch {
                return Err(unavailable(tenant));
            }
            if allow_pending && self.task_apply_pending(tenant) {
                return Ok(TaskReadFrontier::Pending);
            }
            tokio::time::timeout_at(deadline, changed)
                .await
                .map_err(|_| unavailable(tenant))?;
        }
    }
}

#[cfg(test)]
mod cohort_tests {
    use super::*;

    #[test]
    fn read_frontier_later_captured_cohort_covers_starved_waiter_without_retry() {
        let frontier = ReadFrontier::default();
        let a = frontier.request().unwrap();
        let tick_one = frontier.pending().unwrap();
        let b = frontier.request().unwrap();
        assert!(tick_one < b);
        frontier.settle(tick_one, false);
        assert!(!frontier.covers(a));
        // A is deliberately unpolled while B's own fresh native tick completes.
        let tick_two = frontier.pending().unwrap();
        assert_eq!(tick_two, b);
        frontier.settle(tick_two, true);
        assert!(frontier.covers(a));
        assert!(frontier.covers(b));
        assert_eq!(
            frontier.requested.load(Ordering::Acquire),
            2,
            "A issued a hidden retry"
        );
        assert!(frontier.pending().is_none());

        let frontier = ReadFrontier::default();
        frontier.request().unwrap();
        let older_capture = frontier.pending().unwrap();
        let later_waiter = frontier.request().unwrap();
        frontier.settle(older_capture, true);
        assert!(
            !frontier.covers(later_waiter),
            "a tick captured before enqueue covered a later arrival"
        );
        assert_eq!(frontier.pending(), Some(later_waiter));
    }
}
