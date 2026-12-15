//! Background proof of existing cell coverage, with exact-scan fallback.
//! No query enqueues, audits, waits for a worker, or waits for the cache lock.
use crate::index::document::DocumentConverter;
use crate::query::geo::extract_all_geolocs;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tantivy::index::SegmentId;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocSet, Searcher, SegmentReader, TantivyDocument, Term};

pub(crate) const SETTING: &str = "FLAPJACK_GEO_CELL_ACCELERATION";
const SEGMENT_BYTES: usize = 8 * 1024 * 1024;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_ENTRIES: usize = 64;
const PENDING_READERS: usize = 8;
const SEGMENTS_PER_REQUEST: usize = 64;
const AUDIT_TIME: Duration = Duration::from_secs(10);
const INDEX_BYTES: usize = 1024 * 1024;
const BLOCK_BYTES: usize = 1024 * 1024;
const DOCUMENT_BYTES: usize = 64 * 1024;

type Key = (SegmentId, Option<u64>);

pub(crate) fn enabled() -> bool {
    std::env::var(SETTING).is_ok_and(|value| matches!(value.as_str(), "1" | "true"))
}

pub(crate) struct Coverage {
    offsets: Vec<u32>,
    points: Vec<(f64, f64)>,
}
impl Coverage {
    pub(crate) fn locations(&self, doc: u32) -> &[(f64, f64)] {
        &self.points[self.offsets[doc as usize] as usize..self.offsets[doc as usize + 1] as usize]
    }
    fn bytes(&self) -> usize {
        self.offsets.capacity() * 4 + self.points.capacity() * 16
    }
}

struct Request {
    readers: Vec<SegmentReader>,
    converter: Arc<DocumentConverter>,
}
struct Cache {
    entries: VecDeque<(Key, Option<Arc<Coverage>>)>,
    bytes: usize,
}
struct State {
    pending: Mutex<VecDeque<Request>>,
    wake: Condvar,
    cache: Mutex<Cache>,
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

pub(crate) fn enqueue(searcher: Searcher, converter: Arc<DocumentConverter>) {
    if searcher.segment_readers().len() > SEGMENTS_PER_REQUEST {
        return;
    }
    // Segment refs do not retain a Searcher's warmed document-store caches.
    let readers = searcher.segment_readers().to_vec();
    let state = STATE.get_or_init(|| {
        let state = Arc::new(State {
            pending: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            cache: Mutex::new(Cache {
                entries: VecDeque::new(),
                bytes: 0,
            }),
        });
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
    let Ok(mut pending) = state.pending.lock() else {
        return;
    };
    // Coalesce an index's pending generations; keep at most eight reader refs.
    pending.retain(|request| !Arc::ptr_eq(&request.converter, &converter));
    if pending.len() == PENDING_READERS {
        pending.pop_front();
    }
    pending.push_back(Request { readers, converter });
    state.wake.notify_one();
}

fn run(state: Arc<State>) {
    loop {
        let request = {
            let Ok(mut pending) = state.pending.lock() else {
                return;
            };
            while pending.is_empty() {
                let Ok(ready) = state.wake.wait(pending) else {
                    return;
                };
                pending = ready;
            }
            pending.pop_front().expect("nonempty mailbox")
        };
        let deadline = Instant::now() + AUDIT_TIME;
        for reader in &request.readers {
            if Instant::now() >= deadline {
                break;
            }
            let Ok(cache) = state.cache.lock() else {
                return;
            };
            if cache.entries.iter().any(|(id, _)| *id == key(reader)) {
                continue;
            }
            // Full physical-record proof is immutable, including deleted rows.
            // It can safely be reused for another deletion generation or copy.
            let previous = cache.entries.iter().find_map(|(id, entry)| {
                (id.0 == reader.segment_id())
                    .then(|| entry.clone())
                    .flatten()
            });
            drop(cache);
            let coverage = previous.or_else(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    audit(reader, &request.converter, deadline)
                }))
                .ok()
                .flatten()
                .map(Arc::new)
            });
            let Ok(mut cache) = state.cache.lock() else {
                return;
            };
            let bytes = coverage.as_ref().map_or(0, |entry| entry.bytes());
            while cache.entries.len() >= CACHE_ENTRIES || cache.bytes + bytes > CACHE_BYTES {
                if let Some((_, old)) = cache.entries.pop_front() {
                    cache.bytes -= old.as_ref().map_or(0, |entry| entry.bytes());
                }
            }
            cache.bytes += bytes;
            cache.entries.push_back((key(reader), coverage));
            tracing::debug!(segment=%reader.segment_id().uuid_string(), certified=bytes > 0, bytes,
                "geo coverage audit completed");
        }
    }
}

fn audit(
    reader: &SegmentReader,
    converter: &DocumentConverter,
    deadline: Instant,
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
    // One fixed allocation, then shrink before caching. Worker scratch is bounded
    // by 8 MiB plus its possible shrink copy, a 1 MiB block/index and one decoded
    // record from at most 64 KiB serialized bytes. Time is checked between records
    // and postings; no caller ever waits for this background work.
    let mut coverage = Coverage {
        offsets: Vec::with_capacity(count + 1),
        points: Vec::with_capacity(point_capacity),
    };
    for id in 0..reader.max_doc() {
        if Instant::now() >= deadline {
            return None;
        }
        coverage.offsets.push(coverage.points.len() as u32);
        let stored: TantivyDocument = store.get_bounded(id, BLOCK_BYTES, DOCUMENT_BYTES).ok()?;
        let doc = converter
            .from_tantivy(stored, reader.schema(), String::new())
            .ok()?;
        let points = extract_all_geolocs(doc.fields.get("_geoloc"));
        if coverage.points.len().checked_add(points.len())? > point_capacity {
            return None;
        }
        for &(lat, lng) in &points {
            for level in (0..=16).step_by(2) {
                if Instant::now() >= deadline {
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
