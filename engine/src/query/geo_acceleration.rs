//! Background proof of existing cell coverage, with exact-scan fallback.
//! No query enqueues, audits, waits for a worker, or waits for the cache lock.
use crate::index::document::DocumentConverter;
use progress::Progress;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Condvar, Mutex, OnceLock, Weak,
};
use std::time::{Duration, Instant};
use tantivy::index::SegmentId;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocSet, IndexReader, SegmentReader, TantivyDocument, Term};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const SETTING: &str = "FLAPJACK_GEO_CELL_ACCELERATION";
const SEGMENT_BYTES: usize = 8 * 1024 * 1024;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_ENTRIES: usize = 64;
const SEGMENTS_PER_REQUEST: usize = 64;
const AUDIT_TIME: Duration = Duration::from_secs(10);
const INDEX_BYTES: usize = 1024 * 1024;
const BLOCK_BYTES: usize = 1024 * 1024;
const DOCUMENT_BYTES: usize = 64 * 1024;

type Key = (SegmentId, Option<u64>);

pub(crate) fn enabled() -> bool {
    std::env::var(SETTING).map_or(true, |value| matches!(value.as_str(), "1" | "true"))
}

#[derive(Default)]
pub(crate) struct Coverage {
    offsets: Vec<u32>,
    docs: Vec<u32>,
    points: Vec<(f64, f64)>,
}
impl Coverage {
    pub(crate) fn locations(&self, doc: u32) -> &[(f64, f64)] {
        let doc = self.docs.get(doc as usize).copied().unwrap_or(doc) as usize;
        &self.points[self.offsets[doc] as usize..self.offsets[doc + 1] as usize]
    }
    pub(crate) fn location_key(&self, doc: u32) -> Option<u32> {
        self.docs.get(doc as usize).copied()
    }
    fn bytes(&self) -> usize {
        self.offsets.capacity() * 4 + self.points.capacity() * 16 + self.docs.capacity() * 4
    }
}

// Only Index owns this source. Mailboxes and cache eviction notifications are weak.
pub(crate) struct Source {
    id: Arc<std::path::PathBuf>,
    reader: IndexReader,
    converter: Arc<DocumentConverter>,
    live: Arc<AtomicBool>,
    serial: u64,
}
impl Source {
    pub(crate) fn retire(&self) {
        // Closing an index never waits on a search's cache or the audit worker.
        self.live.store(false, Ordering::Release);
    }
    pub(crate) fn new(
        path: &std::path::Path,
        reader: &IndexReader,
        converter: &Arc<DocumentConverter>,
    ) -> Arc<Self> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        Arc::new(Self {
            id: Arc::new(path.canonicalize().unwrap_or_else(|_| path.to_path_buf())),
            reader: reader.clone(),
            converter: converter.clone(),
            live: Arc::new(AtomicBool::new(true)),
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
        })
    }
}
struct Owner {
    id: Arc<std::path::PathBuf>,
    live: Weak<AtomicBool>,
    serial: u64,
}
impl Owner {
    fn new(source: &Source) -> Self {
        Self {
            id: source.id.clone(),
            live: Arc::downgrade(&source.live),
            serial: source.serial,
        }
    }
    fn supersede(&self, source: &Source) {
        if self.id == source.id && self.serial != source.serial {
            if self.serial > source.serial {
                source.retire();
            } else if let Some(old) = self.live.upgrade() {
                old.store(false, Ordering::Release);
            }
        }
    }
}
// Buffers must drop before their reservation is returned, including off-lock discards.
struct Proof {
    data: progress::Progress,
    _permit: OwnedSemaphorePermit,
}
struct Request {
    source: Weak<Source>,
    owner: Owner,
    readers: Vec<Key>,
    progress: Option<(Key, Proof)>,
    _metadata: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
}
impl Request {
    fn prepare_reader(&mut self, reader: &SegmentReader) {
        if self
            .progress
            .as_ref()
            .is_some_and(|(started, _)| started.0 != reader.segment_id())
        {
            self.progress = None;
        }
    }
    fn advance(
        &self,
        reader: &SegmentReader,
        progress: &mut progress::Progress,
        mut available: impl FnMut() -> bool,
    ) -> Option<bool> {
        let source = self.source.upgrade()?;
        progress.advance(reader, &source.converter, || {
            source.live.load(Ordering::Acquire) && available()
        })
    }
}
#[path = "geo_audit_progress.rs"]
mod progress;

#[derive(Default)]
struct Cache {
    entries: VecDeque<(Key, Option<Arc<Coverage>>)>,
    bytes: usize,
    owners: HashMap<Key, (Owner, Weak<Source>)>,
}
// One 64 MiB reservation covers mailbox metadata and all proofs, even while
// being discarded off-lock. A metadata subquota leaves room for audit progress.
// The existing 64 MiB certificate cache and bounded I/O scratch are separate.
const PENDING_BYTES: usize = 64 * 1024 * 1024;
const PROOF_BYTES: usize = 2 * SEGMENT_BYTES;
const REQUEST_BYTES: usize = 8192;
struct State {
    pending: Mutex<VecDeque<Request>>,
    active: Mutex<Option<Owner>>,
    wake: Condvar,
    cache: Mutex<Cache>,
    budget: Arc<Semaphore>,
    metadata: Arc<Semaphore>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            pending: Mutex::default(),
            active: Mutex::default(),
            wake: Condvar::new(),
            cache: Mutex::default(),
            budget: Arc::new(Semaphore::new(PENDING_BYTES)),
            metadata: Arc::new(Semaphore::new(PENDING_BYTES / 2)),
        }
    }
}
static STATE: OnceLock<Arc<State>> = OnceLock::new();
fn key(reader: &SegmentReader) -> Key {
    (reader.segment_id(), reader.delete_opstamp())
}

pub(crate) fn certificate(reader: &SegmentReader) -> Option<Arc<Coverage>> {
    // get(), rather than get_or_init(): even worker initialization is off-query.
    let state = STATE.get()?;
    let cache = state.cache.try_lock().ok()?;
    cache
        .entries
        .iter()
        .find(|(id, _)| *id == key(reader))?
        .1
        .clone()
}

pub(crate) fn enqueue(source: &Arc<Source>) {
    let state = STATE.get_or_init(|| {
        let state = Arc::new(State::default());
        let worker = state.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("geo-coverage-audit".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(move || run(worker))
        {
            tracing::warn!(%error, "geo coverage worker unavailable; exact scan retained");
        }
        state
    });
    state.enqueue(source);
}

fn reserve(pool: &Arc<Semaphore>, bytes: usize) -> Option<OwnedSemaphorePermit> {
    pool.clone().try_acquire_many_owned(bytes as u32).ok()
}
impl State {
    fn queue(&self) -> Option<std::sync::MutexGuard<'_, VecDeque<Request>>> {
        #[cfg(test)]
        slice_tests::before_enqueue();
        self.pending.lock().ok()
    }
    fn trim(pending: &mut VecDeque<Request>) -> Vec<Request> {
        let mut discarded = Vec::new();
        let mut n = 0;
        while n < pending.len() {
            if pending[n]
                .owner
                .live
                .upgrade()
                .is_some_and(|s| s.load(Ordering::Acquire))
            {
                n += 1;
            } else {
                discarded.push(pending.remove(n).unwrap());
            }
        }
        discarded
    }
    fn enqueue(&self, source: &Arc<Source>) {
        loop {
            let Some(mut pending) = self.queue() else {
                return;
            };
            let discarded = Self::trim(&mut pending);
            if !discarded.is_empty() {
                drop(pending);
                drop(discarded);
                continue;
            }
            // Read the current snapshot only after serialization with other enqueues.
            let searcher = source.reader.searcher();
            if !source.live.load(Ordering::Acquire)
                || searcher.segment_readers().len() > SEGMENTS_PER_REQUEST
            {
                drop(pending);
                drop(searcher);
                return;
            }
            let readers = searcher.segment_readers().iter().map(key).collect();
            if let Ok(active) = self.active.lock() {
                if let Some(owner) = &*active {
                    owner.supersede(source);
                }
            }
            if let Some(r) = pending.iter_mut().find(|r| r.owner.id == source.id) {
                r.owner.supersede(source);
                if !source.live.load(Ordering::Acquire) {
                    drop(pending);
                    drop(searcher);
                    return;
                }
                r.source = Arc::downgrade(source);
                r.owner = Owner::new(source);
                r.readers = readers;
            } else {
                let Some(metadata) = reserve(&self.metadata, REQUEST_BYTES) else {
                    drop(pending);
                    drop(searcher);
                    return;
                };
                let Some(reservation) = reserve(&self.budget, REQUEST_BYTES) else {
                    let oldest = pending.iter_mut().find_map(|r| r.progress.take());
                    drop(pending);
                    drop(searcher);
                    drop(metadata);
                    if oldest.is_none() {
                        return;
                    }
                    drop(oldest); // Reservation is returned only after its buffers are freed.
                    continue;
                };
                pending.push_back(Request {
                    source: Arc::downgrade(source),
                    owner: Owner::new(source),
                    readers,
                    progress: None,
                    _metadata: Some((metadata, reservation)),
                });
            }
            drop(pending);
            if let Ok(mut cache) = self.cache.try_lock() {
                for (owner, weak) in cache.owners.values_mut().filter(|(o, _)| o.id == source.id) {
                    owner.supersede(source);
                    if source.live.load(Ordering::Acquire) {
                        *owner = Owner::new(source);
                        *weak = Arc::downgrade(source);
                    }
                }
            }
            drop(searcher);
            self.wake.notify_one();
            return;
        }
    }
    // Outer None is backpressure; inner None is unsupported and must be cached.
    fn proof(&self, make: impl FnOnce() -> Option<Progress>) -> Option<Option<Proof>> {
        let permit = reserve(&self.budget, PROOF_BYTES)?;
        Some(make().map(|data| Proof {
            data,
            _permit: permit,
        }))
    }
    fn turn(&self, mut request: Request, mut available: impl FnMut() -> bool) -> Option<Request> {
        let source = request.source.upgrade()?;
        let pending = self.pending.lock().ok()?;
        for r in pending.iter().filter(|r| r.owner.id == source.id) {
            r.owner.supersede(&source);
        }
        *self.active.lock().ok()? = Some(Owner::new(&source));
        drop(pending);
        if !source.live.load(Ordering::Acquire) {
            return None;
        }
        let searcher = source.reader.searcher();
        // A delete opstamp changes the cache key, not the immutable segment's proof.
        if let Some((id, _)) = &request.progress {
            if let Some(position) = request
                .readers
                .iter()
                .position(|r| r.0 == id.0)
                .filter(|_| {
                    searcher
                        .segment_readers()
                        .iter()
                        .any(|r| r.segment_id() == id.0)
                })
            {
                request.readers.swap(0, position);
            } else {
                request.progress = None;
            }
        }
        let mut readers = std::mem::take(&mut request.readers).into_iter();
        for id in readers.by_ref() {
            let Some(reader) = searcher
                .segment_readers()
                .iter()
                .find(|r| r.segment_id() == id.0)
            else {
                continue;
            };
            let id = key(reader);
            let Ok(mut cache) = self.cache.lock() else {
                return None;
            };
            if cache.entries.iter().any(|(id, _)| *id == key(reader)) {
                cache
                    .owners
                    .insert(key(reader), (Owner::new(&source), Arc::downgrade(&source)));
                drop(cache);
                request.progress = None;
                continue;
            }
            let previous = cache.entries.iter().find_map(|(id, entry)| {
                (id.0 == reader.segment_id())
                    .then(|| entry.clone())
                    .flatten()
            });
            drop(cache);
            request.prepare_reader(reader);
            if request.progress.is_none() && previous.is_none() {
                if let Some(proof) = self.proof(|| Progress::new(reader)) {
                    request.progress = proof.map(|p| (key(reader), p));
                } else {
                    request.readers.push(id);
                    break;
                }
            }
            let saved = request.progress.take().map(|(_, p)| p);
            let outcome = if let Some(previous) = previous {
                drop(saved);
                Some(Ok(previous))
            } else {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut progress = saved?;
                    if request.advance(reader, &mut progress.data, &mut available)? {
                        Some(Ok(Arc::new(progress.data.coverage)))
                    } else {
                        Some(Err(progress))
                    }
                }))
                .ok()
                .flatten()
            };
            let coverage = match outcome {
                Some(Err(progress)) => {
                    request.progress = Some((key(reader), progress));
                    request.readers.push(id);
                    break;
                }
                Some(Ok(coverage)) => Some(coverage),
                None => None,
            };
            let Ok(mut cache) = self.cache.lock() else {
                return None;
            };
            if !source.live.load(Ordering::Acquire) {
                return None;
            }
            let bytes = coverage.as_ref().map_or(0, |entry| entry.bytes());
            while cache.entries.len() >= CACHE_ENTRIES || cache.bytes + bytes > CACHE_BYTES {
                if let Some((old_key, old)) = cache.entries.pop_front() {
                    cache.bytes -= old.as_ref().map_or(0, |entry| entry.bytes());
                    cache.owners.remove(&old_key);
                }
            }
            cache.bytes += bytes;
            cache.entries.push_back((key(reader), coverage));
            cache
                .owners
                .insert(key(reader), (Owner::new(&source), Arc::downgrade(&source)));
            drop(cache);
            // Capacity eviction stays idle; a miss scans until the next write/reload.
            tracing::debug!(segment=%reader.segment_id().uuid_string(), certified=bytes > 0, bytes,
                "geo coverage audit completed");
            break;
        }
        request.readers.extend(readers);
        Some(request)
    }
    fn schedule(&self, mut request: Request) -> Option<Request> {
        self.active.lock().ok()?.take();
        let (next, discarded) = {
            let mut pending = self.pending.lock().ok()?;
            // A reload replaces the reader snapshot, not its immutable segment proof.
            let discarded = pending
                .iter()
                .position(|r| r.source.ptr_eq(&request.source))
                .map(|position| {
                    let mut latest = pending.remove(position).unwrap();
                    std::mem::swap(&mut latest.readers, &mut request.readers);
                    latest
                });
            // Give another index a turn before requeuing this partial audit.
            let next = pending
                .iter()
                .position(|r| r.progress.is_some() && self.budget.available_permits() < PROOF_BYTES)
                .and_then(|n| pending.remove(n))
                .or_else(|| pending.pop_front());
            if !request.readers.is_empty()
                && request
                    .owner
                    .live
                    .upgrade()
                    .is_some_and(|s| s.load(Ordering::Acquire))
            {
                pending.push_back(request);
            }
            let trimmed = Self::trim(&mut pending);
            (next, (discarded, trimmed))
        };
        drop(discarded); // Release old segment/proof storage off the mailbox lock.
        next
    }
}
fn run(state: Arc<State>) {
    let mut next = None;
    loop {
        let request = if let Some(request) = next.take() {
            request
        } else {
            let Ok(mut pending) = state.pending.lock() else {
                return;
            };
            while pending.is_empty() {
                #[cfg(test)]
                worker_liveness_tests::signal(worker_liveness_tests::Signal::Parked);
                let Ok(ready) = state.wake.wait(pending) else {
                    return;
                };
                pending = ready;
            }
            pending.pop_front().expect("nonempty mailbox")
        };
        let deadline = Instant::now() + AUDIT_TIME;
        let Some(request) = state.turn(request, || Instant::now() < deadline) else {
            continue;
        };
        #[cfg(test)]
        let completed_owner = worker_liveness_tests::slice_done(&request, deadline);
        next = state.schedule(request);
        #[cfg(test)]
        if let Some(owner) = completed_owner {
            worker_liveness_tests::signal(worker_liveness_tests::Signal::Complete(owner));
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct Deadline(Option<Instant>);
#[cfg(test)]
impl Deadline {
    fn expired(self) -> bool {
        self.0.is_some_and(|end| Instant::now() >= end)
    }
}
#[cfg(test)]
impl From<Instant> for Deadline {
    fn from(end: Instant) -> Self {
        Self(Some(end))
    }
}
#[cfg(test)]
fn audit_shared(
    reader: &SegmentReader,
    converter: &DocumentConverter,
    deadline: Deadline,
) -> Option<Coverage> {
    let field = reader.schema().get_field("_geo_cells").ok()?;
    let inverted = reader.inverted_index(field).ok()?;
    let store = reader.get_store_reader_bounded(1, INDEX_BYTES).ok()?;
    let count = reader.max_doc() as usize;
    let code_bytes = count.checked_mul(4)?;
    if code_bytes > SEGMENT_BYTES {
        return None;
    }
    let mut coverage = Coverage {
        docs: Vec::with_capacity(count),
        points: Vec::new(),
        offsets: Vec::new(),
    };
    let (mut dictionary, mut point_bytes) = (HashMap::new(), 0);
    for id in 0..reader.max_doc() {
        if deadline.expired() {
            return None;
        }
        let stored: TantivyDocument = store.get_bounded(id, BLOCK_BYTES, DOCUMENT_BYTES).ok()?;
        let points = converter.geolocs_from_tantivy(&stored).ok()?;
        let key: Vec<_> = points
            .iter()
            .map(|p| (p.0.to_bits(), p.1.to_bits()))
            .collect();
        let code = match dictionary.get(&key) {
            Some(code) => *code,
            None => {
                let code = coverage.offsets.len() as u32;
                point_bytes += points.len() * 16;
                coverage.offsets.push(coverage.points.len() as u32);
                coverage.points.extend(points);
                dictionary.insert(key, code);
                if coverage.bytes() > SEGMENT_BYTES
                    || dictionary.capacity() * 40 + point_bytes > SEGMENT_BYTES
                {
                    return None;
                }
                code
            }
        };
        coverage.docs.push(code);
    }
    drop(dictionary);
    let mut members = (0..reader.max_doc()).collect::<Vec<_>>();
    members.sort_unstable_by_key(|id| (coverage.docs[*id as usize], *id));
    coverage.offsets.push(coverage.points.len() as u32);
    if coverage.bytes() > SEGMENT_BYTES {
        return None;
    }
    for docs in members.chunk_by(|a, b| coverage.docs[*a as usize] == coverage.docs[*b as usize]) {
        let cells = coverage
            .locations(docs[0])
            .iter()
            .flat_map(|&(lat, lng)| (0..=16).step_by(2).map(move |level| cell(lat, lng, level)))
            .collect::<BTreeSet<_>>();
        if code_bytes + cells.len() * 32 > SEGMENT_BYTES {
            return None;
        }
        for cell in cells {
            let term = Term::from_field_u64(field, cell);
            let mut postings = inverted
                .read_postings(&term, IndexRecordOption::Basic)
                .ok()??;
            for &id in docs {
                if deadline.expired() || postings.seek(id) != id {
                    return None;
                }
            }
        }
    }
    Some(coverage)
}
#[cfg(test)]
fn audit(
    reader: &SegmentReader,
    converter: &DocumentConverter,
    deadline: impl Into<Deadline>,
) -> Option<Coverage> {
    let deadline = deadline.into();
    audit_shared(reader, converter, deadline).or_else(|| audit_flat(reader, converter, deadline))
}
#[cfg(test)]
fn audit_flat(
    reader: &SegmentReader,
    converter: &DocumentConverter,
    deadline: Deadline,
) -> Option<Coverage> {
    let field = reader.schema().get_field("_geo_cells").ok()?;
    let inverted = reader.inverted_index(field).ok()?;
    let store = reader.get_store_reader_bounded(1, INDEX_BYTES).ok()?;
    let count = reader.max_doc() as usize;
    let offset_bytes = count.checked_add(1)?.checked_mul(4)?;
    let point_capacity = SEGMENT_BYTES.checked_sub(offset_bytes)? / 16;
    if point_capacity == 0 {
        return None;
    }
    // Flat coverage reserves 8 MiB; the single worker's fallback allocation and
    // bounded I/O scratch are transient, separate from the charged mailbox/proofs
    // and 64 MiB certificate cache. Queries never wait for either lock.
    let mut coverage = Coverage {
        offsets: Vec::with_capacity(count + 1),
        docs: Vec::new(),
        points: Vec::with_capacity(point_capacity),
    };
    for id in 0..reader.max_doc() {
        if deadline.expired() {
            return None;
        }
        coverage.offsets.push(coverage.points.len() as u32);
        let stored: TantivyDocument = store.get_bounded(id, BLOCK_BYTES, DOCUMENT_BYTES).ok()?;
        let points = converter.geolocs_from_tantivy(&stored).ok()?;
        if coverage.points.len().checked_add(points.len())? > point_capacity {
            return None;
        }
        for &(lat, lng) in &points {
            for level in (0..=16).step_by(2) {
                if deadline.expired() {
                    return None;
                }
                let term = Term::from_field_u64(field, cell(lat, lng, level));
                let mut postings = inverted
                    .read_postings(&term, IndexRecordOption::Basic)
                    .ok()??;
                if postings.seek(id) != id {
                    return None;
                }
            }
        }
        coverage.points.extend(points);
    }
    coverage.offsets.push(coverage.points.len() as u32);
    coverage.points.shrink_to_fit();
    Some(coverage)
}

// Existing v1.0.36 floor encoding and leading-one, interleaved cell representation.
// This is a reader of those bytes: the writer and stored representation stay put.
fn coordinate(number: f64, span: f64) -> u32 {
    let signed = (number / (span / 4_294_967_296.0))
        .floor()
        .clamp(i32::MIN as f64, i32::MAX as f64) as i64;
    (signed + (1_i64 << 31)) as u32
}
fn cell(lat: f64, lng: f64, level: u32) -> u64 {
    let (lat, lng) = (coordinate(lat, 180.0), coordinate(lng, 360.0));
    let mut value = 1;
    for bit in (32 - level..32).rev() {
        value = (value << 2) | ((((lat >> bit) & 1) as u64) << 1) | ((lng >> bit) & 1) as u64;
    }
    value
}

#[path = "geo_cell_cover.rs"]
mod cover;
pub(crate) use cover::cell_cover;

#[cfg(test)]
pub(crate) fn note_query(certified: usize, decoded: usize, unvisited: usize) {
    QUERY_STATS.with(|stats| {
        let old = stats.get();
        stats.set((old.0 + certified, old.1 + decoded, old.2 + unvisited));
    });
}

#[cfg(test)]
thread_local! { static QUERY_STATS: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) }; }

#[cfg(test)]
#[path = "geo_acceleration_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "geo_differential_tests.rs"]
mod differential_tests;

#[cfg(test)]
#[path = "geo_slice_tests.rs"]
mod slice_tests;

#[cfg(test)]
#[path = "geo_queue_tests.rs"]
mod queue_tests;

#[cfg(test)]
#[path = "geo_worker_liveness_tests.rs"]
mod worker_liveness_tests;
