//! Test-only control of builds, keyed by index directory name: hold a build
//! at its start, make it fail or panic, or refuse it memory. With the
//! `test-support` feature, other crates' tests can hold builds too.
#![cfg_attr(not(test), allow(dead_code))]
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

#[derive(Default)]
struct Hold {
    // (a build reached the hold, the hold was released)
    state: Mutex<(bool, bool)>,
    changed: Condvar,
    // Only segments with more records than this are held.
    over_records: u32,
}

fn holds() -> &'static Mutex<HashMap<String, Arc<Hold>>> {
    static HOLDS: OnceLock<Mutex<HashMap<String, Arc<Hold>>>> = OnceLock::new();
    HOLDS.get_or_init(Default::default)
}

#[derive(Default)]
struct Fault {
    count: AtomicUsize,
    panics: bool,
    refuses: bool,
}

fn failures() -> &'static Mutex<HashMap<String, Arc<Fault>>> {
    static FAILURES: OnceLock<Mutex<HashMap<String, Arc<Fault>>>> = OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

pub struct HoldGuard {
    index: String,
    hold: Arc<Hold>,
}

impl HoldGuard {
    pub fn wait_reached(&self, timeout: Duration) -> bool {
        let state = self.hold.state.lock().unwrap();
        let (state, _) = self
            .hold
            .changed
            .wait_timeout_while(state, timeout, |state| !state.0)
            .unwrap();
        state.0
    }
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        holds().lock().unwrap().remove(&self.index);
        self.hold.state.lock().unwrap().1 = true;
        self.hold.changed.notify_all();
    }
}

#[cfg(feature = "test-support")]
impl crate::IndexManager {
    /// Holds every rank build of `index`, the writer's own included, until
    /// the guard drops.
    pub fn hold_rank_builds_for_test(&self, index: &str) -> HoldGuard {
        hold_static_rank_builds_for_test(index)
    }

    /// Hold a larger replay/merge build while small commits can still publish.
    pub fn hold_rank_builds_over_for_test(&self, index: &str, records: u32) -> HoldGuard {
        hold_static_rank_builds_over_for_test(index, records)
    }
}

pub(crate) fn hold_static_rank_builds_for_test(index: &str) -> HoldGuard {
    hold_static_rank_builds_over_for_test(index, 0)
}

/// Holds builds of `index`'s segments with more than `records` records.
pub(crate) fn hold_static_rank_builds_over_for_test(index: &str, records: u32) -> HoldGuard {
    let hold = Arc::new(Hold {
        over_records: records,
        ..Hold::default()
    });
    holds()
        .lock()
        .unwrap()
        .insert(index.to_string(), Arc::clone(&hold));
    HoldGuard {
        index: index.to_string(),
        hold,
    }
}

/// Blocks a build of `index` while a test holds it.
pub(super) fn checkpoint(index: &str, records: u32) {
    let Some(hold) = holds().lock().unwrap().get(index).cloned() else {
        return;
    };
    if records <= hold.over_records {
        return;
    }
    let mut state = hold.state.lock().unwrap();
    state.0 = true;
    hold.changed.notify_all();
    while !state.1 {
        state = hold.changed.wait(state).unwrap();
    }
}

pub(crate) struct FailGuard {
    index: String,
    fault: Arc<Fault>,
}

impl FailGuard {
    pub(crate) fn count(&self) -> usize {
        self.fault.count.load(Ordering::SeqCst)
    }
}

impl Drop for FailGuard {
    fn drop(&mut self) {
        failures().lock().unwrap().remove(&self.index);
    }
}

pub(crate) fn fail_static_rank_builds_for_test(index: &str) -> FailGuard {
    fault_static_rank_builds(index, Fault::default())
}

pub(crate) fn panic_static_rank_builds_for_test(index: &str) -> FailGuard {
    let panics = true;
    fault_static_rank_builds(
        index,
        Fault {
            panics,
            ..Fault::default()
        },
    )
}

/// The memory budget refuses `index`'s builds, as when memory is short.
pub(crate) fn refuse_static_rank_builds_for_test(index: &str) -> FailGuard {
    let refuses = true;
    fault_static_rank_builds(
        index,
        Fault {
            refuses,
            ..Fault::default()
        },
    )
}

fn fault_static_rank_builds(index: &str, fault: Fault) -> FailGuard {
    let fault = Arc::new(fault);
    failures()
        .lock()
        .unwrap()
        .insert(index.to_string(), Arc::clone(&fault));
    FailGuard {
        index: index.to_string(),
        fault,
    }
}

fn fault(index: &str, refusal: bool) -> bool {
    let Some(fault) = failures().lock().unwrap().get(index).cloned() else {
        return false;
    };
    if fault.refuses != refusal {
        return false;
    }
    fault.count.fetch_add(1, Ordering::SeqCst);
    assert!(!fault.panics, "injected rank build panic");
    true
}

/// Whether a build of `index` must fail, or panics if it must; counts each
/// injected fault.
pub(super) fn injected_failure(index: &str) -> bool {
    fault(index, false)
}

/// Whether the memory budget must refuse a build of `index`.
pub(super) fn injected_refusal(index: &str) -> bool {
    fault(index, true)
}

fn refusal_logs() -> &'static Mutex<HashMap<String, usize>> {
    static LOGS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    LOGS.get_or_init(Default::default)
}

/// Counts a logged memory refusal of a build of `index`.
pub(super) fn note_refusal_log(index: &str) {
    *refusal_logs()
        .lock()
        .unwrap()
        .entry(index.to_string())
        .or_default() += 1;
}

/// Memory refusals logged for builds of `index`.
pub(crate) fn refusal_logs_for_test(index: &str) -> usize {
    refusal_logs()
        .lock()
        .unwrap()
        .get(index)
        .copied()
        .unwrap_or(0)
}
