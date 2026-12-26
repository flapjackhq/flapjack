//! The per-index load lock. A manager's loaders take it
//! (`IndexManager::tenant_load_lock`), and a publication holds it while it
//! renames trees out of and into an index's live name. It is keyed by the
//! index folder's path and shared by the whole process, because publication
//! and repair code run without a manager. Readers of files by path take no
//! lock: they read again when a rename ran during their read
//! (`read_between_renames`).
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

pub(crate) type IndexLoadLock = Arc<Mutex<()>>;

#[derive(Default)]
struct Registry {
    locks: HashMap<PathBuf, Entry>,
    prune_at: usize,
}

struct Entry {
    // Holders keep a lock alive; the registry only finds it for them.
    lock: Weak<Mutex<()>>,
    /// Counted once as renames of the live name start and once as they end:
    /// odd while they run. It lives as long as someone holds the lock, so a
    /// reader holding it sees every rename that overlaps its read.
    renames: u64,
}

fn registry() -> MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The load lock of the index folder at `path`, created if nobody holds one.
pub(crate) fn index_load_lock(path: &Path) -> IndexLoadLock {
    let mut registry = registry();
    if let Some(lock) = registry
        .locks
        .get(path)
        .and_then(|entry| entry.lock.upgrade())
    {
        return lock;
    }
    if registry.locks.len() >= registry.prune_at {
        registry
            .locks
            .retain(|_, entry| entry.lock.strong_count() > 0);
        registry.prune_at = (registry.locks.len() * 2).max(64);
    }
    let lock = Arc::new(Mutex::new(()));
    registry.locks.insert(
        path.to_path_buf(),
        Entry {
            lock: Arc::downgrade(&lock),
            renames: 0,
        },
    );
    lock
}

/// The load lock of `path` only if someone holds it now; never creates one.
fn existing_index_load_lock(path: &Path) -> Option<IndexLoadLock> {
    registry()
        .locks
        .get(path)
        .and_then(|entry| entry.lock.upgrade())
}

/// The rename count of `path`; the caller holds its lock object.
fn renames_of(path: &Path) -> u64 {
    registry().locks.get(path).map_or(0, |entry| entry.renames)
}

fn count_renames(path: &Path) {
    if let Some(entry) = registry().locks.get_mut(path) {
        entry.renames += 1;
    }
}

/// Run `read`, which opens files under the live index folder `live` by path,
/// holding no lock, and answer what it read only if no rename of `live` ran
/// during it. Otherwise (a publication's renames overlapped the read, or run
/// now) wait for them to end and read again. So the brief absence between two
/// renames never reads as no index, no settings or no vectors, and files read
/// together come from one tree. No lock is held while reading, so a read whose
/// cost grows with the index (a whole vector file) never stalls loaders,
/// searches or the renames. `read` must only read. A caller that holds the
/// load lock itself never waits here: renames run only under it.
pub(crate) fn read_between_renames<T>(live: &Path, mut read: impl FnMut() -> T) -> T {
    // Held for the whole read, so the count cannot be dropped and restarted.
    let lock = index_load_lock(live);
    loop {
        let before = renames_of(live);
        if before.is_multiple_of(2) {
            let found = read();
            // A rename the read observed was counted before it was made.
            if renames_of(live) == before {
                return found;
            }
        }
        drop(lock.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// Whether the folder `live`, found absent, is in place once renames of it
/// end. Waits while renames run, and looks again while the count moved since
/// the last look, so a rollback straight after a promotion is waited out too.
/// Absent with no rename running and none since the last look: `false`.
/// Creates no lock for a name nobody holds one for.
pub(crate) fn live_folder_after_renames(live: &Path) -> bool {
    let Some(lock) = existing_index_load_lock(live) else {
        return live.exists();
    };
    loop {
        let before = renames_of(live);
        if before.is_multiple_of(2) {
            if live.exists() {
                return true;
            }
            if renames_of(live) == before {
                return false;
            }
        }
        drop(lock.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// Whether the index at `live` is in place, counting a folder that is absent
/// only because renames of it run now. Unlike `live_folder_after_renames` it
/// never waits, so a caller may hold locks that a load-lock holder wants.
pub(crate) fn live_folder_or_renaming(live: &Path) -> bool {
    if live.is_dir() {
        return true;
    }
    // Held while looking, so the count cannot be dropped and restarted.
    let Some(_lock) = existing_index_load_lock(live) else {
        return live.is_dir();
    };
    loop {
        let before = renames_of(live);
        if !before.is_multiple_of(2) || live.is_dir() {
            return true;
        }
        if renames_of(live) == before {
            return false;
        }
    }
}

/// Run `renames` holding the load lock of the live index folder `live`.
/// Between a rename out of the live name and the next one into it the folder
/// is absent; a loader that finds it absent waits on this lock for the second
/// rename instead of answering "no index", and a reader of files by path
/// reads again (`read_between_renames`). Hold it for renames (and the removal
/// a rollback does just before one) only: never for digests, copies or
/// journal writes, so waiters wait milliseconds.
pub(super) fn with_live_name_held<T>(live: &Path, renames: impl FnOnce() -> T) -> T {
    let lock = index_load_lock(live);
    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    count_renames(live);
    let _held = LiveNameHeld {
        guard: Some(guard),
        lock: &lock,
        live,
    };
    #[cfg(test)]
    let started = std::time::Instant::now();
    let result = renames();
    #[cfg(test)]
    record_hold_for_test(live, started.elapsed());
    result
}

/// Ends the renames' count before the lock is released, also on a panic. A
/// panic inside the renames is a simulated crash (test-support kill points):
/// the disk is left for repair, and the lock must not stay poisoned for every
/// later loader of the index.
struct LiveNameHeld<'a> {
    guard: Option<MutexGuard<'a, ()>>,
    lock: &'a Mutex<()>,
    live: &'a Path,
}

impl Drop for LiveNameHeld<'_> {
    fn drop(&mut self) {
        count_renames(self.live);
        drop(self.guard.take());
        if std::thread::panicking() {
            self.lock.clear_poison();
        }
    }
}

#[cfg(test)]
static HOLDS: Mutex<Vec<(PathBuf, std::time::Duration)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn record_hold_for_test(live: &Path, held: std::time::Duration) {
    HOLDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((live.to_path_buf(), held));
}

/// How long each hold of `live`'s load lock lasted, oldest first.
#[cfg(test)]
pub(crate) fn live_name_holds_for_test(live: &Path) -> Vec<std::time::Duration> {
    HOLDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(path, _)| path == live)
        .map(|(_, held)| *held)
        .collect()
}
