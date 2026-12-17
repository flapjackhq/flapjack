//! Background rank builds: one at a time per index, and at most
//! `build_slots()` at once across the process.
//!
//! A customer search that meets a segment whose arrays a running build will
//! make waits for it, up to its request's bound (`lookup`), then takes the
//! exact ranker; the reason names whether a build was running or none will
//! come.
//! Prefix catalogs and facet tables each use one separate worker in this
//! same pool owner; they never consume array slots or make an array lookup
//! give up its wait.
use super::{
    configured_static_fields, poisoned, CacheState, RankingColumns, RankingColumnsCache,
    UnbuiltRanks,
};
use crate::index::manager::ranking::route::CollectorReason;
use crate::query::executor::observe_rank_wait;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tantivy::{IndexReader, SegmentReader};

pub(super) struct Background {
    /// Attributes the queued or running pass or its rerun builds: a missing
    /// array among them is `RanksBuilding`, any other `RanksUnbuilt`.
    fields: BTreeSet<String>,
    /// The newest reload that asked for a build while a pass was queued or
    /// running; the same job runs it next, so commits during a build start
    /// no further build.
    queued: Option<(IndexReader, PathBuf)>,
}

/// Background builds running at once, process-wide: half the CPUs, at least
/// one. 500 indexes opened cold queue here instead of building together,
/// each slower and all contending with searches.
fn build_slots() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cpus| cpus.get() / 2)
        .max(1)
}

/// Slots for background builds, and the jobs waiting for one, in order.
pub(crate) struct BuildPool {
    slots: usize,
    state: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    running: usize,
    waiting: VecDeque<UnbuiltRanks>,
    catalogs: SideQueue,
    facet_tables: SideQueue,
    #[cfg(test)]
    log: PoolLog,
}

/// One worker thread outside the rank-array slots, and the jobs waiting for
/// it: at most one per index, superseded by that index's latest reload.
#[derive(Default)]
struct SideQueue {
    running: bool,
    jobs: VecDeque<SideBuild>,
}

struct SideBuild {
    cache: Weak<RankingColumnsCache>,
    reader: IndexReader,
    dir: PathBuf,
}

/// The kinds of work the side workers do, each on its own thread.
#[derive(Clone, Copy)]
pub(super) enum Side {
    /// Short-prefix catalogs, after rank arrays exist.
    Catalog,
    /// The facet table of the reader's segments (`facet_table.rs`).
    FacetTable,
}

impl Side {
    fn queue(self, state: &mut PoolState) -> &mut SideQueue {
        match self {
            Side::Catalog => &mut state.catalogs,
            Side::FacetTable => &mut state.facet_tables,
        }
    }

    fn thread_name(self) -> &'static str {
        match self {
            Side::Catalog => "prefix-catalog",
            Side::FacetTable => "facet-table",
        }
    }

    fn run(self, job: &SideBuild) {
        let index = job.dir.file_name().unwrap_or_default().to_string_lossy();
        let budget = crate::MemoryObserver::global();
        match self {
            Side::Catalog => {
                RankingColumnsCache::build_prefixes(&job.cache, &job.reader, &index, budget)
            }
            Side::FacetTable => RankingColumnsCache::build_facet_table(
                &job.cache,
                &job.reader,
                &job.dir,
                &index,
                budget,
            ),
        }
    }
}

/// What a pool did, for tests.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct PoolLog {
    /// Index directory names, one per pass, in the order passes started.
    pub passes: Vec<String>,
    /// Jobs dropped because their index was closed.
    pub dropped: usize,
    pub most_running: usize,
}

impl BuildPool {
    pub(crate) fn new(slots: usize) -> Arc<Self> {
        Arc::new(Self {
            slots: slots.max(1),
            state: Mutex::default(),
        })
    }

    /// (running, waiting) and the log so far.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> (usize, usize, PoolLog) {
        let state = self.state.lock().unwrap();
        (state.running, state.waiting.len(), state.log.clone())
    }

    fn has_waiting(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| !state.waiting.is_empty())
    }

    pub(super) fn queue_side(self: &Arc<Self>, side: Side, ranks: &UnbuiltRanks) {
        let job = SideBuild {
            cache: Arc::downgrade(&ranks.cache),
            reader: ranks.reader.clone(),
            dir: ranks.dir.clone(),
        };
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let queue = side.queue(&mut state);
        if queue.running {
            // At most one waiting reader per index, superseded by its latest
            // commit. Closed indexes are weak and skipped when their turn comes.
            if let Some(queued) = queue
                .jobs
                .iter_mut()
                .find(|queued| queued.cache.ptr_eq(&job.cache))
            {
                *queued = job;
            } else {
                queue.jobs.push_back(job);
            }
            return;
        }
        queue.running = true;
        drop(state);
        let pool = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name(side.thread_name().into())
            .spawn(move || side_work(&pool, side, job))
        {
            if let Ok(mut state) = self.state.lock() {
                let queue = side.queue(&mut state);
                queue.running = false;
                queue.jobs.clear();
            }
            tracing::warn!(%error, worker = side.thread_name(),
                "background worker unavailable; searches keep today's path");
        }
    }
}

/// The pool an index's builds use: the process's one pool on a server. The
/// core unit-test binary runs thousands of unrelated indexes in one process,
/// so there each index gets its own pool of the same size, and tests about
/// contention between indexes share one explicitly (`use_build_pool`).
pub(super) struct PoolRef(Mutex<Arc<BuildPool>>);

impl Default for PoolRef {
    fn default() -> Self {
        let pool = if cfg!(test) {
            BuildPool::new(build_slots())
        } else {
            server_pool()
        };
        Self(Mutex::new(pool))
    }
}

/// The one pool every index on a server shares.
pub(crate) fn server_pool() -> Arc<BuildPool> {
    static SERVER: OnceLock<Arc<BuildPool>> = OnceLock::new();
    Arc::clone(SERVER.get_or_init(|| BuildPool::new(build_slots())))
}

impl PoolRef {
    fn get(&self) -> Arc<BuildPool> {
        Arc::clone(&self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl BuildPool {
    #[cfg(test)]
    pub(crate) fn slots(&self) -> usize {
        self.slots
    }
}

impl RankingColumnsCache {
    /// The arrays `fields` need on every segment, or why a segment lacks one.
    /// Never builds. Until `until`, waits for a build that will make a
    /// missing array and is running or about to take a slot; never for a job
    /// queued behind other indexes' builds. Holds no lock while asleep.
    pub(in crate::index::manager::ranking) fn lookup(
        &self,
        fields: &[String],
        readers: &[SegmentReader],
        until: Option<Instant>,
    ) -> tantivy::Result<Result<Vec<Arc<RankingColumns>>, CollectorReason>> {
        let (started, mut waited) = (Instant::now(), false);
        let mut state = self.state.lock().map_err(|_| poisoned())?;
        loop {
            let found = state.find(fields, readers);
            let left = until.map_or(Duration::ZERO, |until| {
                until.saturating_duration_since(Instant::now())
            });
            if !matches!(found, Err(CollectorReason::RanksBuilding))
                || left.is_zero()
                || self.queued_for_a_slot()
            {
                if waited {
                    observe_rank_wait(started.elapsed(), found.is_ok());
                }
                return Ok(found);
            }
            #[cfg(test)]
            if !waited {
                self.lookups_slept
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            waited = true;
            // Releases the lock while asleep; woken by every claim release
            // and every end of a background build.
            state = self
                .released
                .wait_timeout(state, left)
                .map_err(|_| poisoned())?
                .0;
        }
    }

    /// Lookups that went to sleep waiting for a build on this index.
    #[cfg(test)]
    pub(crate) fn lookups_slept(&self) -> usize {
        self.lookups_slept.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Background builds started for this index.
    #[cfg(test)]
    pub(crate) fn background_thread_count(&self) -> usize {
        self.background_threads
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether a rerun is queued on this index's background build.
    #[cfg(test)]
    pub(crate) fn background_rerun_queued(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .background
            .as_ref()
            .is_some_and(|running| running.queued.is_some())
    }

    #[cfg(test)]
    pub(crate) fn use_build_pool(&self, pool: Arc<BuildPool>) {
        *self.pool.0.lock().unwrap() = pool;
    }

    #[cfg(test)]
    pub(crate) fn build_pool(&self) -> Arc<BuildPool> {
        self.pool.get()
    }

    /// Whether this index's job waits in its pool's queue behind other
    /// indexes' builds, which can take seconds to reach it.
    fn queued_for_a_slot(&self) -> bool {
        let pool = self.pool.get();
        let queued = pool.state.lock().is_ok_and(|slots| {
            slots
                .waiting
                .iter()
                .any(|job| std::ptr::eq(&*job.cache, self))
        });
        queued
    }

    /// Wakes searches waiting in `lookup`. Taking the lock first means a
    /// search between its check and its sleep cannot miss the wake.
    fn wake_waiters(&self) {
        drop(self.state.lock());
        self.released.notify_all();
    }

    fn end_background(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.background = None;
        }
        // A pass that panicked stored nothing: its waiting searches stop now.
        self.released.notify_all();
    }
}

impl CacheState {
    fn find(
        &self,
        fields: &[String],
        readers: &[SegmentReader],
    ) -> Result<Vec<Arc<RankingColumns>>, CollectorReason> {
        let mut found = Vec::with_capacity(readers.len());
        let mut gap = None;
        for reader in readers {
            let id = reader.segment_id();
            let entry = self.segments.get(&id);
            let ids = match entry.map(|entry| &entry.ids) {
                Some(Err(reason)) => return Err(*reason),
                Some(Ok(ids)) => Some(ids),
                None => None,
            };
            let mut columns = Vec::with_capacity(fields.len());
            let mut absent = Vec::new();
            for field in fields {
                match entry.and_then(|entry| entry.columns.get(field)) {
                    Some(Ok(column)) => columns.push(Arc::clone(column)),
                    Some(Err(reason)) => return Err(*reason),
                    None => absent.push(field),
                }
            }
            match (entry, ids) {
                (Some(entry), Some(ids)) if absent.is_empty() => {
                    found.push(Arc::new(RankingColumns {
                        columns,
                        id_ranks: Arc::clone(ids),
                        fields: fields.to_vec(),
                        ordered: Arc::clone(&entry.ordered),
                    }))
                }
                _ => {
                    let coming = self.building.contains(&id)
                        || self.background.as_ref().is_some_and(|background| {
                            absent
                                .iter()
                                .all(|field| background.fields.contains(*field))
                        });
                    if !coming {
                        gap = Some(CollectorReason::RanksUnbuilt);
                    } else if gap.is_none() {
                        gap = Some(CollectorReason::RanksBuilding);
                    }
                }
            }
        }
        gap.map_or(Ok(found), Err)
    }
}

/// Ends the index's background build if its pass unwinds. Weak, so it does
/// not count as a holder of the cache.
struct Running(Option<Weak<RankingColumnsCache>>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(cache) = self.0.take().and_then(|cache| cache.upgrade()) {
            cache.end_background();
        }
    }
}

impl UnbuiltRanks {
    pub(super) fn spawn_catalog(&self) {
        if self.cache.prefixes_pending(&self.reader) {
            self.cache.pool.get().queue_side(Side::Catalog, self);
        }
    }

    /// Queues the facet table of this reload's segments; never waits.
    pub(super) fn spawn_facet_table(&self) {
        self.cache.pool.get().queue_side(Side::FacetTable, self);
    }
    /// Builds in the background; requests take the exact ranker until it
    /// ends. While this index's build is queued or running, this queues a
    /// rerun on it instead of starting another.
    pub fn spawn(self) {
        self.spawn_facet_table();
        let fields = configured_static_fields(&self.dir);
        let Ok(mut state) = self.cache.state.lock() else {
            return;
        };
        if let Some(running) = state.background.as_mut() {
            running.fields.extend(fields);
            running.queued = Some((self.reader.clone(), self.dir.clone()));
            return;
        }
        state.background = Some(Background {
            fields: fields.into_iter().collect(),
            queued: None,
        });
        drop(state);
        #[cfg(test)]
        self.cache
            .background_threads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pool = self.cache.pool.get();
        let Ok(mut slots) = pool.state.lock() else {
            self.cache.end_background();
            return;
        };
        if slots.running >= pool.slots {
            let cache = Arc::clone(&self.cache);
            slots.waiting.push_back(self);
            drop(slots);
            // Queued behind other builds: searches waiting for it stop now.
            cache.wake_waiters();
            return;
        }
        slots.running += 1;
        #[cfg(test)]
        {
            slots.log.most_running = slots.log.most_running.max(slots.running);
        }
        drop(slots);
        let (cache, dir) = (Arc::clone(&self.cache), self.dir.clone());
        let worker = Arc::clone(&pool);
        if let Err(error) = std::thread::Builder::new()
            .name("static-ranks".into())
            .spawn(move || work(&worker, self))
        {
            if let Ok(mut slots) = pool.state.lock() {
                slots.running -= 1;
            }
            cache.end_background();
            tracing::warn!(
                "[RANKING {}] rank build thread not started: {error}",
                dir.display()
            );
        }
    }

    /// Runs passes while this index has a rerun queued. Returns the job,
    /// now holding its rerun, when other indexes' jobs wait for a slot: it
    /// goes to the back of the queue so one busy index cannot keep a slot.
    fn run_background(mut self, pool: &Arc<BuildPool>) -> Option<Self> {
        let mut guard = Running(Some(Arc::downgrade(&self.cache)));
        let mut ran = false;
        loop {
            let Ok(mut state) = self.cache.state.lock() else {
                return None;
            };
            // The job is the cache's only holder: its index was closed,
            // deleted or moved. Drop the job and the files it maps.
            let closed = Arc::strong_count(&self.cache) == 1;
            // A rerun queued while this job waited supersedes its reader.
            let queued = state
                .background
                .as_mut()
                .and_then(|running| running.queued.take());
            if closed || (queued.is_none() && ran) {
                // Cleared under the same lock that queues, so no request is
                // lost.
                state.background = None;
                self.cache.released.notify_all();
                guard.0 = None;
                #[cfg(test)]
                if closed {
                    if let Ok(mut slots) = pool.state.lock() {
                        slots.log.dropped += 1;
                    }
                }
                return None;
            }
            if let Some((reader, dir)) = queued {
                (self.reader, self.dir) = (reader, dir);
            }
            drop(state);
            if ran && pool.has_waiting() {
                guard.0 = None;
                return Some(self);
            }
            #[cfg(test)]
            if let Ok(mut slots) = pool.state.lock() {
                let name = self.dir.file_name().unwrap_or_default();
                slots.log.passes.push(name.to_string_lossy().into_owned());
            }
            self.run_arrays(None);
            self.prepare_default_order();
            self.spawn_catalog();
            ran = true;
        }
    }
}

#[cfg(test)]
#[path = "background_wake_tests.rs"]
mod wake_tests;

/// A build slot's thread: runs jobs until none wait. A job that panics ends
/// only its own index's build (its `Running` guard), never the slot.
fn work(pool: &Arc<BuildPool>, mut job: UnbuiltRanks) {
    loop {
        let unwound = std::panic::AssertUnwindSafe(|| job.run_background(pool));
        let requeued = std::panic::catch_unwind(unwound).ok().flatten();
        let woken = requeued.as_ref().map(|job| Arc::clone(&job.cache));
        let Ok(mut slots) = pool.state.lock() else {
            return;
        };
        slots.waiting.extend(requeued);
        let next = slots.waiting.pop_front();
        slots.running -= usize::from(next.is_none());
        drop(slots);
        // A rerun sent to the back of the queue: its waiting searches stop.
        if let Some(cache) = woken {
            cache.wake_waiters();
        }
        match next {
            Some(next) => job = next,
            None => return,
        }
    }
}

/// A side worker has its own single slot, outside the rank-array count.
fn side_work(pool: &BuildPool, side: Side, mut job: SideBuild) {
    loop {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| side.run(&job)));
        if result.is_err() {
            tracing::warn!(index = %job.dir.display(), worker = side.thread_name(),
                "background build panicked; searches keep today's path");
        }
        let Ok(mut state) = pool.state.lock() else {
            return;
        };
        let queue = side.queue(&mut state);
        match queue.jobs.pop_front() {
            Some(next) => job = next,
            None => {
                queue.running = false;
                return;
            }
        }
    }
}

impl crate::IndexManager {
    /// Offer idle startup work only after search-triggered builds and side workers.
    pub fn startup_warmup_ready(&self) -> bool {
        server_pool().state.lock().is_ok_and(|s| {
            s.running == 0 && s.waiting.is_empty() && !s.catalogs.running && !s.facet_tables.running
        })
    }
}
