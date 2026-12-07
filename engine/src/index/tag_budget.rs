//! Memory budget for tag searches, held by the `IndexManager`.
//!
//! A routed search charges each word's fixed list-map allowance while its
//! words plan, then the planned tags: grown at once if there is room, else
//! released and waited for once more. Each wait is bounded and holds no
//! budget; a search the plan sends to today's path never waits for tags.
//! Several words go to today's path when their upper bound (4 bytes per
//! record plus the allowance, per word) exceeds a quarter of the budget.
use crate::index::manager::tagged_route::TodaysPath;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Upper cap on the default budget.
const DEFAULT_CAP_BYTES: u64 = 1536 * 1024 * 1024;
/// Overrides the budget, in MiB.
pub const BUDGET_ENV: &str = "FLAPJACK_TAGGED_SEARCH_BUDGET_MB";
/// Longest wait for budget before a search answers 503.
pub(crate) const CHARGE_WAIT: Duration = Duration::from_millis(100);

pub struct TagBudget {
    limit: AtomicU64,
    used: Mutex<u64>,
    freed: Condvar,
    /// Executions ranked from tags since start, for `/metrics`.
    routed: AtomicU64,
    /// Of those, executions of several words, and the record positions they
    /// read for proximity.
    routed_several: AtomicU64,
    position_reads: AtomicU64,
    /// Routed executions that counted their matches first and ranked them
    /// all, and those that counted and then fell back to the tags.
    ranked_all: AtomicU64,
    count_fallbacks: AtomicU64,
    /// Searches that walked: by how they stopped, records walked, rounds.
    stopped_top: AtomicU64,
    stopped_proved: AtomicU64,
    stopped_budget: AtomicU64,
    walked: AtomicU64,
    walk_rounds: AtomicU64,
    /// Executions kept on today's path since start, by reason, in
    /// `TodaysPath::ALL` order, for `/metrics`.
    todays_path: [AtomicU64; TodaysPath::ALL.len()],
    /// Searches answered 503 because the budget had no room in time.
    exhausted: AtomicU64,
    /// Searches waiting for room now.
    waiting: AtomicU64,
    /// Longest wait for room, in milliseconds: `CHARGE_WAIT` outside tests.
    wait_ms: AtomicU64,
}

impl TagBudget {
    /// A quarter of the detected memory limit, capped at 1.5 GiB; the cap
    /// itself when no limit is detected. `FLAPJACK_TAGGED_SEARCH_BUDGET_MB`
    /// overrides both.
    pub fn from_environment() -> Self {
        let configured = std::env::var(BUDGET_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|mb| mb.saturating_mul(1024 * 1024));
        let limit = configured.unwrap_or_else(|| {
            let (system, _) =
                crate::index::memory_observer::MemoryObserver::global().system_memory_limit();
            default_limit(system as u64)
        });
        Self::with_limit(limit)
    }

    pub fn with_limit(limit: u64) -> Self {
        TagBudget {
            limit: AtomicU64::new(limit),
            used: Mutex::new(0),
            freed: Condvar::new(),
            routed: AtomicU64::new(0),
            routed_several: AtomicU64::new(0),
            position_reads: AtomicU64::new(0),
            ranked_all: AtomicU64::new(0),
            count_fallbacks: AtomicU64::new(0),
            stopped_top: AtomicU64::new(0),
            stopped_proved: AtomicU64::new(0),
            stopped_budget: AtomicU64::new(0),
            walked: AtomicU64::new(0),
            walk_rounds: AtomicU64::new(0),
            todays_path: Default::default(),
            exhausted: AtomicU64::new(0),
            waiting: AtomicU64::new(0),
            wait_ms: AtomicU64::new(CHARGE_WAIT.as_millis() as u64),
        }
    }

    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    /// Replaces the limit; charges already held stay.
    pub fn set_limit(&self, limit: u64) {
        self.limit.store(limit, Ordering::Relaxed);
        self.freed.notify_all();
    }

    /// Executions ranked from tags since start.
    pub fn routed_searches(&self) -> u64 {
        self.routed.load(Ordering::Relaxed)
    }

    pub(crate) fn note_routed(&self) {
        self.routed.fetch_add(1, Ordering::Relaxed);
    }

    /// Routed executions of several words since start.
    pub fn routed_several_word_searches(&self) -> u64 {
        self.routed_several.load(Ordering::Relaxed)
    }

    /// Record positions read for proximity since start.
    pub fn position_reads(&self) -> u64 {
        self.position_reads.load(Ordering::Relaxed)
    }

    /// A routed execution's report, once it has collected.
    pub(crate) fn note_execution(&self, execution: &crate::types::TagExecution) {
        if execution.words > 1 {
            self.routed_several.fetch_add(1, Ordering::Relaxed);
        }
        self.position_reads
            .fetch_add(execution.position_reads, Ordering::Relaxed);
        self.ranked_all
            .fetch_add(execution.ranked_all, Ordering::Relaxed);
        let answered = execution.ranked_all
            + execution.stop_top
            + execution.stop_proved
            + execution.stop_budget;
        self.count_fallbacks.fetch_add(
            execution.counted.saturating_sub(answered),
            Ordering::Relaxed,
        );
        for (counter, value) in [
            (&self.stopped_top, execution.stop_top),
            (&self.stopped_proved, execution.stop_proved),
            (&self.stopped_budget, execution.stop_budget),
            (&self.walked, execution.walked),
            (&self.walk_rounds, execution.walk_rounds),
        ] {
            counter.fetch_add(value, Ordering::Relaxed);
        }
    }

    /// Searches answered by the walk since start, by how it stopped: the
    /// top bucket only, proved, or on budget; then records walked and rounds.
    pub fn walk_stops(&self) -> [u64; 5] {
        [
            &self.stopped_top,
            &self.stopped_proved,
            &self.stopped_budget,
            &self.walked,
            &self.walk_rounds,
        ]
        .map(|counter| counter.load(Ordering::Relaxed))
    }

    /// Routed executions answered by ranking every counted match.
    pub fn ranked_all_searches(&self) -> u64 {
        self.ranked_all.load(Ordering::Relaxed)
    }

    /// Routed executions that counted, then fell back to the tags: each
    /// paid for a count it did not use.
    pub fn count_fallbacks(&self) -> u64 {
        self.count_fallbacks.load(Ordering::Relaxed)
    }

    pub(crate) fn note_todays_path(&self, reason: TodaysPath) {
        self.todays_path[reason as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Executions kept on today's path since start, per reason (the
    /// `TodaysPath` variant name), every reason listed.
    pub fn todays_path_counts(&self) -> Vec<(String, u64)> {
        TodaysPath::ALL
            .iter()
            .map(|reason| {
                let count = self.todays_path[*reason as usize].load(Ordering::Relaxed);
                (format!("{reason:?}"), count)
            })
            .collect()
    }

    /// Searches answered 503 since start because the budget had no room.
    pub fn exhausted_searches(&self) -> u64 {
        self.exhausted.load(Ordering::Relaxed)
    }

    pub(crate) fn note_exhausted(&self) {
        self.exhausted.fetch_add(1, Ordering::Relaxed);
    }

    /// The longest wait for room before a search answers 503.
    pub(crate) fn wait(&self) -> Duration {
        Duration::from_millis(self.wait_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn set_wait(&self, wait: Duration) {
        self.wait_ms
            .store(wait.as_millis() as u64, Ordering::Relaxed);
    }

    /// Searches waiting for room now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> u64 {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Bytes currently charged.
    pub fn used(&self) -> u64 {
        *self.used.lock().unwrap()
    }

    /// Charges `bytes`, waiting up to `wait` for room. `None` when there was
    /// no room in time; the caller holds nothing while it waits.
    pub(crate) fn charge(self: &Arc<Self>, bytes: u64, wait: Duration) -> Option<BudgetCharge> {
        let deadline = Instant::now() + wait;
        let mut used = self.used.lock().unwrap();
        loop {
            if used.saturating_add(bytes) <= self.limit() {
                *used += bytes;
                return Some(BudgetCharge {
                    budget: Arc::clone(self),
                    bytes,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            self.waiting.fetch_add(1, Ordering::Relaxed);
            used = self.freed.wait_timeout(used, deadline - now).unwrap().0;
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn release(&self, bytes: u64) {
        let mut used = self.used.lock().unwrap();
        *used = used.saturating_sub(bytes);
        drop(used);
        self.freed.notify_all();
    }
}

pub(crate) fn default_limit(system_limit: u64) -> u64 {
    if system_limit == 0 {
        DEFAULT_CAP_BYTES
    } else {
        (system_limit / 4).min(DEFAULT_CAP_BYTES)
    }
}

/// Bytes held against the budget; released when dropped.
pub(crate) struct BudgetCharge {
    budget: Arc<TagBudget>,
    bytes: u64,
}

impl BudgetCharge {
    /// Sets the charge to `bytes` without waiting. Shrinking always succeeds;
    /// growing succeeds only when the budget has room now.
    pub(crate) fn resize(&mut self, bytes: u64) -> bool {
        if bytes <= self.bytes {
            self.budget.release(self.bytes - bytes);
            self.bytes = bytes;
            return true;
        }
        let extra = bytes - self.bytes;
        let mut used = self.budget.used.lock().unwrap();
        if used.saturating_add(extra) > self.budget.limit() {
            return false;
        }
        *used += extra;
        self.bytes = bytes;
        true
    }
}

impl Drop for BudgetCharge {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// One multi-query request's tagged sub-searches. A sub-search starts only
/// while the bounds of its running siblings stay under half the budget, so
/// a request's own searches queue behind each other instead of waiting on
/// the shared budget for siblings that run far longer.
#[derive(Debug, Default)]
pub struct TagFanOut {
    running: Mutex<u64>,
    finished: Condvar,
}

impl TagFanOut {
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits until `bound` fits beside the running siblings under `half`,
    /// or no sibling runs. Holds no budget while waiting.
    pub(crate) fn enter(self: &Arc<Self>, bound: u64, half: u64) -> FanOutSlot {
        let mut running = self.running.lock().unwrap();
        while *running > 0 && running.saturating_add(bound) > half {
            running = self.finished.wait(running).unwrap();
        }
        *running += bound;
        FanOutSlot {
            group: Arc::clone(self),
            bound,
        }
    }

    #[cfg(test)]
    pub(crate) fn running(&self) -> u64 {
        *self.running.lock().unwrap()
    }
}

pub(crate) struct FanOutSlot {
    group: Arc<TagFanOut>,
    bound: u64,
}

impl Drop for FanOutSlot {
    fn drop(&mut self) {
        let mut running = self.group.running.lock().unwrap();
        *running = running.saturating_sub(self.bound);
        drop(running);
        self.group.finished.notify_all();
    }
}
