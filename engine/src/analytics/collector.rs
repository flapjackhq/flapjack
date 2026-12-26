//! Stub summary for engine/src/analytics/collector.rs.
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::Notify;

use super::config::AnalyticsConfig;
use super::mutation;
use super::native_work::{run_native, AnalyticsWorkPermit, NativeWorkQueue};
use super::schema::{
    is_recommendation_fallback_identity, InsightEvent, SearchEvent,
    RECOMMENDATION_FALLBACK_IDENTITY_MARKER, RECOMMENDATION_REQUEST_EVENT_TYPE,
};
use super::writer;

/// Maximum number of debug events retained in the ring buffer.
const DEBUG_BUFFER_CAP: usize = 3000;
const FLUSH_LATENCY_SAMPLE_CAP: usize = 2048;

/// A debug entry recorded for every event received via POST /1/events,
/// regardless of whether it passed validation. Used by the event debugger UI.
const MAX_PENDING_EVENTS: usize = 20_000;
const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;
pub const PARKED_EVENTS_UNRESOLVED: &str =
    "Parked event data is awaiting index deletion cleanup. Repeat the request.";

#[cfg(test)]
#[path = "parked_deletion_tests.rs"]
mod parked_deletion;

#[cfg(test)]
#[path = "retry_deletion_tests.rs"]
mod retry_deletion;

#[cfg(any(test, feature = "test-support"))]
type InsightWriteHook = Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;

// Count all retained fields without making a payload copy or writing a log.
fn buffered_weight(event: &impl std::fmt::Debug) -> usize {
    use std::fmt::Write;
    struct Bytes(usize);
    impl std::fmt::Write for Bytes {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            self.0 = self.0.saturating_add(value.len());
            Ok(())
        }
    }
    let mut bytes = Bytes(std::mem::size_of_val(event));
    let _ = write!(&mut bytes, "{event:?}");
    bytes.0
}

struct InsightFlushBatch {
    index: String,
    events: Vec<InsightEvent>,
    bytes: usize,
    path: Option<std::path::PathBuf>,
    epoch: mutation::EventEpoch,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugEvent {
    #[serde(skip)]
    pub received_at_ms: Option<i64>,
    pub timestamp_ms: i64,
    pub index: String,
    pub event_type: String,
    pub event_subtype: Option<String>,
    pub event_name: String,
    pub user_token: String,
    #[serde(skip)]
    pub authenticated_user_token: Option<String>,
    pub object_ids: Vec<String>,
    pub filters: Option<Vec<String>>,
    pub object_data: Option<Vec<super::schema::InsightEventObjectData>>,
    pub http_code: u16,
    pub validation_errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnalyticsMetricsSnapshot {
    pub accepted_events_total: u64,
    pub dropped_events_total: u64,
    pub flush_latency_p99_ms: f64,
    pub rollup_windows_generated_total: u64,
    pub rollup_events_generated_total: u64,
    pub rollup_latest_nonempty_window_end_ms: i64,
    pub soak_marker_first_event_timestamp_ms: i64,
    pub rollup_generation_latency_p99_ms: f64,
}

/// Central analytics event collector.
///
/// Buffers events in memory and flushes to Parquet files either on a timer
/// or when the buffer reaches a threshold size. Uses `std::mem::take` to
/// swap the buffer without holding the lock during I/O.
pub struct AnalyticsCollector {
    config: AnalyticsConfig,
    /// Canonical tenant root bound by IndexManager. Absence is the durable
    /// admission fence across restart; the memory fence covers in-flight
    /// deletion before the tenant directory is removed.
    index_data_dir: OnceLock<std::path::PathBuf>,
    #[cfg(test)]
    fail_next_quarantine_remove: AtomicBool,
    /// Linearizes search ingestion, flush publication, and exact-index deletion.
    search_mutation: Mutex<SearchMemory>,
    #[cfg(test)]
    search_record_after_lock_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    flush_requested: Notify,
    native_work: Arc<NativeWorkQueue>,
    #[cfg(test)]
    search_flush_after_take_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Linearizes insight ingestion, batch take, and deletion admission.
    insight_mutation: Mutex<()>,
    /// Prevents an exact-user purge from committing while a taken insight
    /// batch is still publishing. Exact-index deletion deliberately uses its
    /// existing admission and per-index fences so it need not wait for I/O.
    /// Paths needing both locks acquire this before `insight_mutation`.
    insight_publication: Mutex<()>,
    insight_buffer: Mutex<Vec<InsightEvent>>,
    insight_retries: Mutex<Vec<InsightFlushBatch>>,
    insight_capacity: Mutex<()>,
    insight_pending: AtomicUsize,
    insight_bytes: AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    insight_write_hook: Mutex<Option<InsightWriteHook>>,
    #[cfg(test)]
    insight_retry_after_failure_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    insight_requests: Arc<tokio::sync::RwLock<()>>,
    #[cfg(any(test, feature = "test-support"))]
    insight_flush_after_take_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(any(test, feature = "test-support"))]
    insight_purge_before_lock_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    insight_purge_locked_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    index_purge_before_lock_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    debug_buffer: Mutex<VecDeque<DebugEvent>>,
    shutdown: Notify,
    #[cfg(any(test, feature = "test-support"))]
    periodic_flush_completion: tokio::sync::watch::Sender<u64>,
    #[cfg(any(test, feature = "test-support"))]
    periodic_flush_loop_started: Notify,
    accepted_events_total: AtomicU64,
    dropped_events_total: AtomicU64,
    flush_latency_ms_samples: Mutex<VecDeque<f64>>,
    rollup_windows_generated_total: AtomicU64,
    rollup_events_generated_total: AtomicU64,
    rollup_latest_nonempty_window_end_ms: AtomicI64,
    soak_marker_user_token: Option<String>,
    soak_marker_first_event_timestamp_ms: AtomicI64,
    rollup_latency_ms_samples: Mutex<VecDeque<f64>>,
}

#[derive(Default)]
struct SearchMemory {
    events: Vec<SearchEvent>,
    bytes: usize,
    epochs: HashMap<String, Result<mutation::EventEpoch, String>>,
    query_ids: HashMap<String, QueryIdEntry>,
    deleted: HashSet<String>,
}

/// Capacity follows a request until its events enter the retained buffer.
pub struct InsightReservation {
    collector: Arc<AnalyticsCollector>,
    events: Vec<InsightEvent>,
    bytes: usize,
    count: usize,
    charged: bool,
}
impl InsightReservation {
    pub fn record(mut self) -> Result<Vec<InsightEvent>, crate::error::FlapjackError> {
        self.collector
            .record_insights(self.events.clone(), true, true)?;
        self.charged = !self.collector.config.enabled || self.events.is_empty();
        Ok(std::mem::take(&mut self.events))
    }
}
impl Drop for InsightReservation {
    fn drop(&mut self) {
        if self.charged {
            self.collector.release_insights(self.count, self.bytes);
        }
    }
}

#[derive(Clone)]
pub struct QueryIdEntry {
    pub query: String,
    pub index_name: String,
    pub timestamp_ms: i64,
}

impl AnalyticsCollector {
    /// TODO: Document AnalyticsCollector.new.
    pub fn new(config: AnalyticsConfig) -> Arc<Self> {
        let soak_marker_user_token = std::env::var("FLAPJACK_LOADTEST_SOAK_MARKER_USER_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        Arc::new(Self {
            config,
            index_data_dir: OnceLock::new(),
            #[cfg(test)]
            fail_next_quarantine_remove: AtomicBool::new(false),
            search_mutation: Mutex::new(SearchMemory::default()),
            #[cfg(test)]
            search_record_after_lock_hook: Mutex::new(None),
            flush_requested: Notify::new(),
            native_work: NativeWorkQueue::new(),
            #[cfg(test)]
            search_flush_after_take_hook: Mutex::new(None),
            insight_mutation: Mutex::new(()),
            insight_publication: Mutex::new(()),
            insight_buffer: Mutex::new(Vec::with_capacity(256)),
            insight_retries: Mutex::new(Vec::new()),
            insight_capacity: Mutex::new(()),
            insight_pending: AtomicUsize::new(0),
            insight_bytes: AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            insight_write_hook: Mutex::new(None),
            #[cfg(test)]
            insight_retry_after_failure_hook: Mutex::new(None),
            insight_requests: Arc::new(tokio::sync::RwLock::new(())),
            #[cfg(any(test, feature = "test-support"))]
            insight_flush_after_take_hook: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            insight_purge_before_lock_hook: Mutex::new(None),
            #[cfg(test)]
            insight_purge_locked_hook: Mutex::new(None),
            #[cfg(test)]
            index_purge_before_lock_hook: Mutex::new(None),
            debug_buffer: Mutex::new(VecDeque::with_capacity(DEBUG_BUFFER_CAP)),
            shutdown: Notify::new(),
            #[cfg(any(test, feature = "test-support"))]
            periodic_flush_completion: tokio::sync::watch::channel(0).0,
            #[cfg(any(test, feature = "test-support"))]
            periodic_flush_loop_started: Notify::new(),
            accepted_events_total: AtomicU64::new(0),
            dropped_events_total: AtomicU64::new(0),
            flush_latency_ms_samples: Mutex::new(VecDeque::with_capacity(FLUSH_LATENCY_SAMPLE_CAP)),
            rollup_windows_generated_total: AtomicU64::new(0),
            rollup_events_generated_total: AtomicU64::new(0),
            rollup_latest_nonempty_window_end_ms: AtomicI64::new(0),
            soak_marker_user_token,
            soak_marker_first_event_timestamp_ms: AtomicI64::new(0),
            rollup_latency_ms_samples: Mutex::new(VecDeque::with_capacity(
                FLUSH_LATENCY_SAMPLE_CAP,
            )),
        })
    }

    pub fn config(&self) -> &AnalyticsConfig {
        &self.config
    }

    pub(crate) fn bind_index_data_dir(&self, data_dir: std::path::PathBuf) {
        let _ = self.index_data_dir.set(data_dir);
    }

    /// Never waits, so callers may hold `insight_mutation`. An index whose
    /// folder is being replaced by renames right now is present.
    fn index_is_absent(&self, index_name: &str) -> bool {
        self.index_data_dir.get().is_some_and(|data_dir| {
            crate::index::manager::validate_index_name(index_name).is_err()
                || !crate::index::manager::publication::live_folder_or_renaming(
                    &data_dir.join(index_name),
                )
        })
    }

    fn index_admission_closed(&self, index_name: &str) -> bool {
        let deleted = self
            .search_mutation
            .lock()
            .unwrap()
            .deleted
            .contains(index_name);
        deleted || self.index_is_absent(index_name)
    }

    /// Record a search event. The admission owner protects memory only.
    pub fn record_search(&self, event: SearchEvent) {
        if !self.config.enabled
            || self.native_work.is_closed()
            || self.index_is_absent(&event.index_name)
        {
            return;
        }
        let epoch = mutation::event_epoch(&self.config, &event.index_name);
        let weight = buffered_weight(&event);
        #[cfg(test)]
        let hook = self.search_record_after_lock_hook.lock().unwrap().clone();
        let should_flush = {
            let mut memory = self.search_mutation.lock().unwrap();
            #[cfg(test)]
            if let Some(hook) = hook {
                hook();
            }
            if memory.deleted.contains(&event.index_name)
                || epoch.as_ref().is_ok_and(|epoch| !epoch.is_current())
            {
                return;
            }
            if memory.events.len() >= MAX_PENDING_EVENTS
                || memory.bytes.saturating_add(weight) > MAX_PENDING_BYTES
            {
                self.dropped_events_total.fetch_add(1, Ordering::Relaxed);
                drop(memory);
                tracing::warn!("[analytics] Search buffer full; dropping event");
                self.flush_requested.notify_one();
                return;
            }
            memory.bytes += weight;
            if let Some(ref qid) = event.query_id {
                memory.query_ids.insert(
                    qid.clone(),
                    QueryIdEntry {
                        query: event.query.clone(),
                        index_name: event.index_name.clone(),
                        timestamp_ms: event.timestamp_ms,
                    },
                );
            }
            memory
                .epochs
                .entry(event.index_name.clone())
                .or_insert(epoch);
            memory.events.push(event);
            self.accepted_events_total.fetch_add(1, Ordering::Relaxed);
            memory.events.len() >= self.config.flush_size
        };
        if should_flush {
            self.flush_requested.notify_one();
        }
    }

    /// Record an insight event (click, conversion, view).
    pub fn record_insight(&self, event: InsightEvent) {
        if self.record_insights(vec![event], false, false).is_err() {
            self.dropped_events_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn try_record_insights(
        &self,
        events: Vec<InsightEvent>,
    ) -> Result<(), crate::error::FlapjackError> {
        self.record_insights(events, true, false)
    }

    fn record_insights(
        &self,
        mut events: Vec<InsightEvent>,
        wait: bool,
        reserved: bool,
    ) -> Result<(), crate::error::FlapjackError> {
        if !self.config.enabled || events.is_empty() {
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp_millis();
        for event in &mut events {
            event.timestamp.get_or_insert(now);
            event.received_at_ms.get_or_insert(now);
        }
        let should_flush = {
            let _mutation = if wait {
                self.insight_mutation.lock().unwrap()
            } else {
                self.insight_mutation
                    .try_lock()
                    .map_err(|_| crate::error::FlapjackError::QueueFull)?
            };
            // The Insights API does not check that an index exists, so a closed or
            // absent index is no reason to refuse the request. Its events are
            // counted as dropped, never stored: they could bring back a deleted
            // index's analytics or land in a later index of the same name.
            let (dropped, events): (Vec<_>, Vec<_>) = events
                .into_iter()
                .partition(|event| self.index_admission_closed(&event.index));
            let weight =
                |events: &[InsightEvent]| events.iter().map(buffered_weight).sum::<usize>();
            if reserved {
                self.release_insights(dropped.len(), weight(&dropped));
            } else {
                self.reserve_insight_capacity(events.len(), weight(&events))?;
            }
            for event in dropped.iter().chain(&events) {
                self.record_soak_marker_event_if_match(&event.user_token);
            }
            self.accepted_events_total
                .fetch_add((dropped.len() + events.len()) as u64, Ordering::Relaxed);
            self.dropped_events_total
                .fetch_add(dropped.len() as u64, Ordering::Relaxed);
            let mut buffer = self.insight_buffer.lock().unwrap();
            buffer.extend(events);
            buffer.len() >= self.config.flush_size
        };
        if should_flush {
            self.flush_requested.notify_one();
        }
        Ok(())
    }

    fn reserve_insight_capacity(
        &self,
        count: usize,
        bytes: usize,
    ) -> Result<(), crate::error::FlapjackError> {
        let _capacity = self.insight_capacity.lock().unwrap();
        if self.native_work.is_closed()
            || self
                .insight_pending
                .load(Ordering::Relaxed)
                .saturating_add(count)
                > MAX_PENDING_EVENTS
            || self
                .insight_bytes
                .load(Ordering::Relaxed)
                .saturating_add(bytes)
                > MAX_PENDING_BYTES
        {
            return Err(crate::error::FlapjackError::QueueFull);
        }
        self.insight_pending.fetch_add(count, Ordering::Relaxed);
        self.insight_bytes.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }

    /// Charge queued requests, including stripe waiters, against the event budget.
    pub fn reserve_insights(
        self: &Arc<Self>,
        mut events: Vec<InsightEvent>,
    ) -> Result<InsightReservation, crate::error::FlapjackError> {
        let now = chrono::Utc::now().timestamp_millis();
        for event in &mut events {
            event.timestamp.get_or_insert(now);
            event.received_at_ms.get_or_insert(now);
        }
        let bytes = events.iter().map(buffered_weight).sum();
        // Even an empty request occupies one queue entry until it completes.
        let count = events.len().max(1);
        self.reserve_insight_capacity(count, bytes)?;
        Ok(InsightReservation {
            collector: Arc::clone(self),
            events,
            bytes,
            count,
            charged: true,
        })
    }

    pub fn reserve_native_work(&self) -> Result<AnalyticsWorkPermit, crate::error::FlapjackError> {
        self.native_work.reserve()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn subscribe_native_completion_for_test(&self) -> tokio::sync::watch::Receiver<u64> {
        self.native_work.subscribe()
    }

    pub async fn drain_native_work(&self) {
        self.native_work.drain().await;
    }

    /// The stop owner awaits this native publication against its absolute deadline.
    pub async fn flush_for_shutdown(self: Arc<Self>) -> Result<(), crate::error::FlapjackError> {
        run_native(move || {
            self.flush_all();
            self.shutdown();
        })
        .await
    }

    pub async fn wait_for_flush_request(&self) {
        self.flush_requested.notified().await;
    }

    pub fn pending_insight_events(&self) -> usize {
        self.insight_pending.load(Ordering::Relaxed)
    }

    fn release_insights(&self, count: usize, bytes: usize) {
        self.insight_pending.fetch_sub(count, Ordering::Relaxed);
        self.insight_bytes.fetch_sub(bytes, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_insight_write_hook_for_test(&self, hook: Option<InsightWriteHook>) {
        *self.insight_write_hook.lock().unwrap() = hook;
    }

    #[cfg(any(test, feature = "test-support"))]
    fn insight_write_checkpoint(&self, after_publish: bool) -> Result<(), String> {
        let hook = self.insight_write_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(after_publish)?;
        }
        Ok(())
    }

    /// Record one successfully admitted Recommend request in the existing
    /// durable insight pipeline. The public Insights validator cannot create
    /// this internal discriminator.
    pub fn record_recommendation_request(
        &self,
        index_name: &str,
        model: &str,
        user_token: Option<&str>,
        user_ip: Option<&str>,
        query_id: Option<String>,
        timestamp_ms: i64,
    ) {
        let identity = writer::recommendation_user_identity(user_token, user_ip);
        self.record_insight(InsightEvent {
            received_at_ms: None,
            event_type: RECOMMENDATION_REQUEST_EVENT_TYPE.to_string(),
            event_subtype: Some(model.to_string()),
            event_name: "Recommend request".to_string(),
            index: index_name.to_string(),
            user_token: identity,
            authenticated_user_token: user_token
                .is_none()
                .then(|| RECOMMENDATION_FALLBACK_IDENTITY_MARKER.to_string()),
            query_id,
            object_ids: Vec::new(),
            object_ids_alt: Vec::new(),
            filters: None,
            object_data: None,
            positions: None,
            timestamp: Some(timestamp_ms),
            value: None,
            currency: None,
            interleaving_team: None,
        });
    }

    /// Record a debug event entry for the event debugger UI.
    pub fn record_debug_event(&self, mut event: DebugEvent) {
        event
            .received_at_ms
            .get_or_insert_with(|| chrono::Utc::now().timestamp_millis());
        let _mutation = self.insight_mutation.lock().unwrap();
        if self.index_admission_closed(&event.index) {
            return;
        }
        let mut buf = self.debug_buffer.lock().unwrap();
        if buf.len() >= DEBUG_BUFFER_CAP {
            buf.pop_front();
        }
        buf.push_back(event);
    }

    /// Query recent debug events from the ring buffer, applying optional filters.
    /// Returns events in reverse-chronological order (newest first), capped at `limit`.
    pub fn get_debug_events(
        &self,
        limit: usize,
        index: Option<&str>,
        event_type: Option<&str>,
        status: Option<&str>,
        from_timestamp_ms: Option<i64>,
        until_timestamp_ms: Option<i64>,
    ) -> Vec<DebugEvent> {
        let buf = self.debug_buffer.lock().unwrap();
        buf.iter()
            .rev()
            .filter(|e| {
                if let Some(idx) = index {
                    if e.index != idx {
                        return false;
                    }
                }
                if let Some(et) = event_type {
                    if e.event_type != et {
                        return false;
                    }
                }
                if let Some(st) = status {
                    match st {
                        "ok" if e.http_code != 200 => {
                            return false;
                        }
                        "error" if e.http_code == 200 => {
                            return false;
                        }
                        _ => {}
                    }
                }
                if let Some(from_ms) = from_timestamp_ms {
                    if e.timestamp_ms < from_ms {
                        return false;
                    }
                }
                if let Some(until_ms) = until_timestamp_ms {
                    if e.timestamp_ms > until_ms {
                        return false;
                    }
                }
                true
            })
            .take(limit)
            .cloned()
            .collect()
    }

    /// Look up a queryID to correlate with the original search.
    pub fn lookup_query_id(&self, query_id: &str) -> Option<QueryIdEntry> {
        self.search_mutation
            .lock()
            .unwrap()
            .query_ids
            .get(query_id)
            .cloned()
    }

    /// Flush search events to Parquet. Swaps buffer to avoid holding lock during I/O.
    pub fn flush_searches(&self) {
        let flush_started_at = Instant::now();
        let (events, mut epochs) = {
            let mut memory = self.search_mutation.lock().unwrap();
            memory.bytes = 0;
            (
                std::mem::take(&mut memory.events),
                std::mem::take(&mut memory.epochs),
            )
        };
        if events.is_empty() {
            return;
        }
        #[cfg(test)]
        if let Some(hook) = self.search_flush_after_take_hook.lock().unwrap().clone() {
            hook();
        }

        // Group events by index_name for per-index Parquet files
        let mut by_index: std::collections::HashMap<String, Vec<SearchEvent>> =
            std::collections::HashMap::new();
        for event in events {
            by_index
                .entry(event.index_name.clone())
                .or_default()
                .push(event);
        }

        let mut dropped_events = 0_u64;
        for (index_name, index_events) in by_index {
            let dir = self.config.searches_dir(&index_name);
            match epochs
                .remove(&index_name)
                .expect("snapshot captured every index")
                .and_then(|epoch| {
                    mutation::with_index_mutation(&self.config, &index_name, || {
                        if !epoch.is_current() || self.index_admission_closed(&index_name) {
                            return Ok(false);
                        }
                        writer::flush_search_events(&index_events, &dir)?;
                        Ok(true)
                    })
                }) {
                Ok(true) => tracing::debug!(
                    "[analytics] Flushed {} search events for {}",
                    index_events.len(),
                    index_name
                ),
                Ok(false) => dropped_events += index_events.len() as u64,
                Err(e) => {
                    dropped_events += index_events.len() as u64;
                    tracing::error!(
                        "[analytics] Failed to flush {} search events for {}: {}",
                        index_events.len(),
                        index_name,
                        e
                    );
                }
            }
        }
        if dropped_events > 0 {
            self.dropped_events_total
                .fetch_add(dropped_events, Ordering::Relaxed);
        }
        self.record_flush_latency_sample(flush_started_at.elapsed().as_secs_f64() * 1000.0);
    }

    /// Flush insight events to Parquet.
    pub fn flush_insights(&self) {
        let flush_started_at = Instant::now();
        let _publication = self.insight_publication.lock().unwrap();
        let batches = {
            let _mutation = self.insight_mutation.lock().unwrap();
            let events = std::mem::take(&mut *self.insight_buffer.lock().unwrap());
            let mut batches = std::mem::take(&mut *self.insight_retries.lock().unwrap());
            let mut by_index: std::collections::HashMap<String, Vec<InsightEvent>> =
                std::collections::HashMap::new();
            for event in events {
                by_index.entry(event.index.clone()).or_default().push(event);
            }
            for (index, events) in by_index {
                match mutation::event_epoch(&self.config, &index) {
                    Ok(epoch) => batches.push(InsightFlushBatch {
                        bytes: events.iter().map(buffered_weight).sum(),
                        index,
                        events,
                        path: None,
                        epoch,
                    }),
                    Err(error) => {
                        tracing::error!(
                            error,
                            "[analytics] Keeping events until their mutation owner recovers"
                        );
                        self.insight_buffer.lock().unwrap().extend(events);
                    }
                }
            }
            batches
        };
        if batches.is_empty() {
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = self.insight_flush_after_take_hook.lock().unwrap().clone() {
            hook();
        }
        for mut batch in batches {
            let count = batch.events.len();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                mutation::with_index_mutation(&self.config, &batch.index, || {
                    if !batch.epoch.is_current() {
                        return Ok(false);
                    }
                    // A deletion that closed the name purges its events or
                    // reopens it. Nobody does that for a name that is gone
                    // otherwise: a moved source, a removed HA replica.
                    if self
                        .search_mutation
                        .lock()
                        .unwrap()
                        .deleted
                        .contains(&batch.index)
                    {
                        return Err("analytics index admission is closed".to_owned());
                    }
                    if self.index_is_absent(&batch.index) {
                        return Ok(false);
                    }
                    if batch.path.is_none() {
                        batch.path = Some(writer::insight_batch_path(
                            &self.config.events_dir(&batch.index),
                        )?);
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    self.insight_write_checkpoint(false)?;
                    writer::flush_insight_events_at_path(
                        &batch.events,
                        batch.path.as_ref().unwrap(),
                    )?;
                    #[cfg(any(test, feature = "test-support"))]
                    self.insight_write_checkpoint(true)?;
                    Ok(true)
                })
            }))
            .unwrap_or_else(|_| Err("analytics publication panicked".into()));
            match result {
                Ok(persisted) => {
                    self.release_insights(count, batch.bytes);
                    if !persisted {
                        self.dropped_events_total
                            .fetch_add(count as u64, Ordering::Relaxed);
                    }
                }
                Err(error) => {
                    #[cfg(test)]
                    if let Some(hook) = self
                        .insight_retry_after_failure_hook
                        .lock()
                        .unwrap()
                        .clone()
                    {
                        hook();
                    }
                    let _mutation = self.insight_mutation.lock().unwrap();
                    if batch.epoch.is_current() {
                        self.insight_retries.lock().unwrap().push(batch);
                    } else {
                        self.release_insights(count, batch.bytes);
                        self.dropped_events_total
                            .fetch_add(count as u64, Ordering::Relaxed);
                    }
                    tracing::error!(
                        error,
                        "[analytics] Insight flush failed; accepted events retained for retry"
                    );
                }
            }
        }
        self.record_flush_latency_sample(flush_started_at.elapsed().as_secs_f64() * 1000.0);
    }

    fn retain_insights(&self, keep: impl Fn(&InsightEvent) -> bool) -> u64 {
        let (mut removed, mut bytes) = (0, 0);
        {
            let mut filter = |event: &InsightEvent| {
                if keep(event) {
                    true
                } else {
                    removed += 1;
                    bytes += buffered_weight(event);
                    false
                }
            };
            self.insight_buffer.lock().unwrap().retain(&mut filter);
            let mut retries = self.insight_retries.lock().unwrap();
            for batch in retries.iter_mut() {
                batch.events.retain(&mut filter);
                batch.bytes = batch.events.iter().map(buffered_weight).sum();
            }
            retries.retain(|batch| !batch.events.is_empty());
        }
        self.release_insights(removed, bytes);
        removed as u64
    }

    /// Retire memory and taken generations before clearing disk, then reopen ingestion.
    pub fn clear_index(&self, index: &str) -> Result<u64, String> {
        let _publication = self.insight_publication.lock().unwrap();
        self.retire_index_memory(index)?;
        let result = mutation::clear_index(&self.config, index);
        self.activate_index(index);
        result
    }

    /// Flush all buffers (called at shutdown or periodically).
    pub fn flush_all(&self) {
        self.flush_searches();
        self.flush_insights();
    }

    /// Run the complete periodic analytics mutation pass. HTTP-layer
    /// schedulers call this only while holding the process-wide release
    /// mutation permit, keeping persistence and cache eviction inside one
    /// admitted effect.
    pub fn run_periodic_flush_pass(&self) {
        self.flush_all();
        self.evict_old_query_ids();
        #[cfg(any(test, feature = "test-support"))]
        self.periodic_flush_completion
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Observe actual periodic-pass completion in tests, across blocking I/O.
    #[cfg(any(test, feature = "test-support"))]
    pub fn subscribe_periodic_flush_completion_for_test(
        &self,
    ) -> tokio::sync::watch::Receiver<u64> {
        self.periodic_flush_completion.subscribe()
    }

    /// Wait for the actual interval registration without a scheduler heuristic.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_for_periodic_flush_start_for_test(&self) {
        self.periodic_flush_loop_started.notified().await;
    }

    /// Generate one rollup through the same exact-index admission owner as
    /// deletion, so a stale scheduler snapshot cannot recreate deleted data.
    pub fn flush_rollup_window_with_event_count(
        &self,
        index_name: &str,
        tier: &str,
        window_start_ms: i64,
        window_end_ms: i64,
    ) -> Result<(std::path::PathBuf, i64), String> {
        mutation::with_index_mutation(&self.config, index_name, || {
            if self.index_admission_closed(index_name) {
                return Err("analytics index is pending deletion".to_string());
            }
            writer::flush_rollup_window_with_event_count(
                &self.config,
                index_name,
                tier,
                window_start_ms,
                window_end_ms,
            )
        })
    }

    /// Fence late ingress and atomically move persisted analytics out of the
    /// canonical namespace before the tenant tree is removed.
    pub fn stage_index_deletion(
        &self,
        index_name: &str,
        quarantine: &std::path::Path,
    ) -> Result<(), String> {
        #[cfg(test)]
        if let Some(hook) = self.index_purge_before_lock_hook.lock().unwrap().clone() {
            hook();
        }
        let _insight_mutation = self.insight_mutation.lock().unwrap();
        self.search_mutation
            .lock()
            .unwrap()
            .deleted
            .insert(index_name.to_string());
        if let Err(error) = mutation::stage_index_root(&self.config, index_name, quarantine) {
            self.search_mutation
                .lock()
                .unwrap()
                .deleted
                .remove(index_name);
            return Err(error);
        }
        Ok(())
    }

    /// Restore staged analytics when physical tenant removal did not commit.
    pub fn rollback_index_deletion(
        &self,
        index_name: &str,
        quarantine: &std::path::Path,
    ) -> Result<(), String> {
        let _insight_mutation = self.insight_mutation.lock().unwrap();
        mutation::rollback_staged_index_root(&self.config, index_name, quarantine)?;
        self.search_mutation
            .lock()
            .unwrap()
            .deleted
            .remove(index_name);
        Ok(())
    }

    /// Commit exact-index in-memory deletion and erase the staged filesystem
    /// tree. A transient erase failure leaves the lifecycle fence in place for
    /// startup or an explicit absent-index retry.
    pub fn finish_index_deletion(
        &self,
        index_name: &str,
        quarantine: &std::path::Path,
    ) -> Result<(), String> {
        self.retire_index_memory(index_name)?;
        mutation::with_index_mutation(&self.config, index_name, || {
            self.erase_retired_index_deletion(quarantine)
        })?;
        self.search_mutation
            .lock()
            .unwrap()
            .deleted
            .remove(index_name);
        Ok(())
    }

    /// Free the per-name quarantine of a committed deletion and return the
    /// folder its analytics now wait in for erasure.
    pub(crate) fn retire_staged_index_deletion(
        &self,
        index_name: &str,
    ) -> Result<Option<std::path::PathBuf>, String> {
        let _insight_mutation = self.insight_mutation.lock().unwrap();
        mutation::retire_staged_index_root(&self.config, index_name)
    }

    /// Commit old buffered data before the lifecycle owner releases the name.
    pub(crate) fn retire_index_memory(&self, index_name: &str) -> Result<(), String> {
        let _insight_mutation = self.insight_mutation.lock().unwrap();
        mutation::retire_event_epoch(&self.config, index_name)?;
        self.search_mutation
            .lock()
            .unwrap()
            .deleted
            .insert(index_name.to_string());
        self.purge_index_memory_locked(index_name)
    }

    /// Erase only the staged tree; safe after a new live generation is created.
    pub(crate) fn erase_retired_index_deletion(
        &self,
        quarantine: &std::path::Path,
    ) -> Result<(), String> {
        #[cfg(test)]
        if self
            .fail_next_quarantine_remove
            .swap(false, Ordering::SeqCst)
        {
            return Err("injected analytics quarantine erase failure".to_string());
        }
        mutation::remove_quarantine(&self.config, quarantine)
    }

    fn purge_index_memory_locked(&self, index_name: &str) -> Result<(), String> {
        {
            let mut memory = self.search_mutation.lock().unwrap();
            memory.events.retain(|event| event.index_name != index_name);
            memory.bytes = memory.events.iter().map(buffered_weight).sum();
            memory.epochs.remove(index_name);
            memory
                .query_ids
                .retain(|_, entry| entry.index_name != index_name);
        }
        self.retain_insights(|event| event.index != index_name);
        {
            let mut debug = self
                .debug_buffer
                .lock()
                .map_err(|error| format!("analytics debug buffer poisoned: {error}"))?;
            debug.retain(|event| event.index != index_name);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn place_on_separate_filesystem_for_test(&self) {
        mutation::place_on_separate_filesystem_for_test(&self.config);
    }

    #[cfg(test)]
    pub(crate) fn set_erase_hook_for_test(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        mutation::set_erase_hook_for_test(&self.config, hook);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_quarantine_remove_for_test(&self) {
        self.fail_next_quarantine_remove
            .store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn deleting_index_count(&self) -> usize {
        self.search_mutation.lock().unwrap().deleted.len()
    }

    /// Reactivate analytics admission only after the lifecycle owner has made
    /// the exact tenant visible again.
    /// Every save calls this on a runtime worker, so it takes only the memory
    /// lock. An erasure holds `insight_mutation` while it waits for a running
    /// analytics query, and that query needs a worker to finish.
    pub fn activate_index(&self, index_name: &str) {
        self.search_mutation
            .lock()
            .unwrap()
            .deleted
            .remove(index_name);
    }

    /// Collect primary identities before erasure so their derived profiles can be ordered and cleared.
    pub fn user_tokens_for_purge(
        &self,
        user_token: &str,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let _publication = self.insight_publication.lock().map_err(|e| e.to_string())?;
        let _mutation = self.insight_mutation.lock().map_err(|e| e.to_string())?;
        self.user_tokens_for_purge_locked(user_token, &self.events_dirs_for_user_token_purge(None)?)
    }

    fn user_tokens_for_purge_locked(
        &self,
        user_token: &str,
        events_dirs: &[(std::path::PathBuf, std::path::PathBuf)],
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let mut tokens = std::collections::BTreeSet::from([user_token.to_owned()]);
        {
            let buffer = self.insight_buffer.lock().unwrap();
            let retries = self.insight_retries.lock().unwrap();
            for event in buffer
                .iter()
                .chain(retries.iter().flat_map(|batch| batch.events.iter()))
            {
                if (event.user_token == user_token
                    || event.authenticated_user_token.as_deref() == Some(user_token))
                    && !is_recommendation_fallback_identity(event)
                {
                    tokens.insert(event.user_token.clone());
                }
            }
        }
        for (_, events_dir) in events_dirs {
            tokens.extend(writer::user_tokens_for_purge(events_dir, user_token)?);
        }
        Ok(tokens)
    }

    /// Purge all insight events for a user token from memory and on-disk analytics data.
    /// Returns number of removed events.
    pub fn purge_user_token(&self, user_token: &str) -> Result<u64, String> {
        self.purge_user_token_matching_index(user_token, None, None, None)
    }

    /// Purge insight events for a user token only where the event's index matches.
    /// Returns number of removed events.
    pub fn purge_user_token_where_index(
        &self,
        user_token: &str,
        index_matches: &dyn Fn(&str) -> bool,
    ) -> Result<u64, String> {
        self.purge_user_token_matching_index(user_token, Some(index_matches), None, None)
    }

    /// Erase only when every affected profile owner is held by the caller.
    pub fn purge_user_token_with_profile_tokens(
        &self,
        user_token: &str,
        profile_tokens: &std::collections::BTreeSet<String>,
    ) -> Result<u64, String> {
        self.purge_user_token_matching_index(user_token, None, Some(profile_tokens), None)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_insight_hook_for_test(&self, before_purge: bool, hook: Arc<dyn Fn() + Send + Sync>) {
        let target = if before_purge {
            &self.insight_purge_before_lock_hook
        } else {
            &self.insight_flush_after_take_hook
        };
        *target.lock().unwrap() = Some(hook);
    }

    pub fn admission_root(&self) -> Option<&std::path::Path> {
        self.index_data_dir.get().map(std::path::PathBuf::as_path)
    }

    pub fn insight_request_gate(&self) -> Arc<tokio::sync::RwLock<()>> {
        Arc::clone(&self.insight_requests)
    }

    pub fn event_indexes_for_prefix(&self, prefix: &str) -> Result<Vec<String>, String> {
        let _publication = self
            .insight_publication
            .lock()
            .map_err(|_| "Analytics publication lock unavailable")?;
        let _mutation = self
            .insight_mutation
            .lock()
            .map_err(|_| "Analytics mutation lock unavailable")?;
        let mut indexes: BTreeSet<String> = self
            .insight_buffer
            .lock()
            .map_err(|_| "Analytics buffer unavailable")?
            .iter()
            .filter(|event| event.index.starts_with(prefix))
            .map(|event| event.index.clone())
            .collect();
        indexes.extend(
            self.insight_retries
                .lock()
                .map_err(|_| "Analytics retry buffer unavailable")?
                .iter()
                .flat_map(|batch| &batch.events)
                .filter(|event| event.index.starts_with(prefix))
                .map(|event| event.index.clone()),
        );
        for (root, events) in
            self.events_dirs_for_user_token_purge(Some(&|index| index.starts_with(prefix)))?
        {
            let present = mutation::with_index_root_mutation(root.clone(), || {
                writer::collect_event_artifacts(&events).map(|files| !files.is_empty())
            })?;
            if present {
                indexes.extend(
                    root.file_name()
                        .and_then(AnalyticsConfig::value_from_path_component),
                );
            }
        }
        indexes.extend(
            self.parked_event_indexes()?
                .into_iter()
                .filter(|index| index.starts_with(prefix)),
        );
        Ok(indexes.into_iter().collect())
    }

    fn parked_event_indexes(&self) -> Result<Vec<String>, String> {
        let root = self
            .config
            .retired_index_deletions_dir()
            .parent()
            .unwrap()
            .to_path_buf();
        let unavailable = || PARKED_EVENTS_UNRESOLVED.to_owned();
        if !writer::preflight_insight_events_purge(&root).map_err(|_| unavailable())? {
            return Ok(Vec::new());
        }
        let mut indexes = Vec::new();
        let root_depth = root.components().count();
        for entry in std::fs::read_dir(&root).map_err(|_| unavailable())? {
            let entry = entry.map_err(|_| unavailable())?;
            let files =
                writer::collect_event_artifacts(&entry.path()).map_err(|_| unavailable())?;
            if files.iter().any(|path| {
                path.components()
                    .skip(root_depth)
                    .any(|part| part.as_os_str() == "events")
            }) {
                let index = AnalyticsConfig::value_from_path_component(&entry.file_name())
                    .ok_or_else(|| PARKED_EVENTS_UNRESOLVED.to_owned())?;
                indexes.push(index);
            }
        }
        Ok(indexes)
    }

    pub fn purge_user_token_before_where_index(
        &self,
        user_token: &str,
        cutoff_ms: i64,
        index_matches: &dyn Fn(&str) -> bool,
    ) -> Result<u64, String> {
        self.purge_user_token_matching_index(user_token, Some(index_matches), None, Some(cutoff_ms))
    }

    fn purge_user_token_matching_index(
        &self,
        user_token: &str,
        index_matches: Option<&dyn Fn(&str) -> bool>,
        profile_tokens: Option<&std::collections::BTreeSet<String>>,
        cutoff_ms: Option<i64>,
    ) -> Result<u64, String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = self.insight_purge_before_lock_hook.lock().unwrap().clone() {
            hook();
        }
        let _publication = self
            .insight_publication
            .lock()
            .map_err(|error| format!("analytics insight publication lock poisoned: {error}"))?;
        let _mutation = self
            .insight_mutation
            .lock()
            .map_err(|error| format!("analytics insight mutation lock poisoned: {error}"))?;
        #[cfg(test)]
        if let Some(hook) = self.insight_purge_locked_hook.lock().unwrap().take() {
            hook();
        }
        if cutoff_ms.is_some()
            && self
                .parked_event_indexes()?
                .iter()
                .any(|index| index_matches.is_none_or(|matches| matches(index)))
        {
            return Err(PARKED_EVENTS_UNRESOLVED.to_owned());
        }
        let events_dirs = self.events_dirs_for_user_token_purge(index_matches)?;
        if let Some(tokens) = profile_tokens {
            if !self
                .user_tokens_for_purge_locked(user_token, &events_dirs)?
                .is_subset(tokens)
            {
                return Err(
                    "user profile identities changed before erasure; retry deletion".into(),
                );
            }
        }

        let removed_from_buffer = self.retain_insights(|event| {
            (event.user_token != user_token
                && event.authenticated_user_token.as_deref() != Some(user_token))
                || is_recommendation_fallback_identity(event)
                || cutoff_ms.is_some_and(|cutoff| {
                    event.received_at_ms.is_some_and(|receipt| receipt > cutoff)
                })
                || !index_matches.is_none_or(|matches| matches(&event.index))
        });

        let removed_from_debug = {
            let mut buf = self.debug_buffer.lock().unwrap();
            let before = buf.len();
            buf.retain(|event| {
                (event.user_token != user_token
                    && event.authenticated_user_token.as_deref() != Some(user_token))
                    || cutoff_ms.is_some_and(|cutoff| {
                        event.received_at_ms.is_some_and(|receipt| receipt > cutoff)
                    })
                    || !index_matches.is_none_or(|matches| matches(&event.index))
            });
            (before - buf.len()) as u64
        };

        let mut removed_from_disk = 0_u64;
        for (index_root, events_dir) in events_dirs {
            removed_from_disk += mutation::with_index_root_mutation(index_root, || {
                writer::purge_insight_events_before(&events_dir, user_token, cutoff_ms)
            })?;
        }

        Ok(removed_from_buffer + removed_from_debug + removed_from_disk)
    }

    /// Resolve every selected on-disk events root before deleting from any
    /// in-memory or persisted store. `symlink_metadata` deliberately does not
    /// follow the configured root or events leaves outside the analytics tree.
    fn events_dirs_for_user_token_purge(
        &self,
        index_matches: Option<&dyn Fn(&str) -> bool>,
    ) -> Result<Vec<(std::path::PathBuf, std::path::PathBuf)>, String> {
        match std::fs::symlink_metadata(&self.config.data_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "refusing to traverse symlinked analytics path {}",
                    self.config.data_dir.display()
                ));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "analytics data root is not a directory: {}",
                    self.config.data_dir.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(format!(
                    "Failed to stat analytics data dir {}: {}",
                    self.config.data_dir.display(),
                    error
                ));
            }
        }

        let entries = std::fs::read_dir(&self.config.data_dir)
            .map_err(|e| format!("Failed to read analytics data dir: {}", e))?;
        let mut events_dirs = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read analytics entry: {}", e))?;
            let file_type = entry.file_type().map_err(|e| {
                format!(
                    "Failed to stat analytics entry {}: {}",
                    entry.path().display(),
                    e
                )
            })?;
            if file_type.is_symlink() {
                return Err(format!(
                    "refusing to traverse symlinked analytics path {}",
                    entry.path().display()
                ));
            }
            let index_dir = entry.path();
            if !file_type.is_dir() {
                continue;
            }
            if index_matches.is_some_and(|matches| {
                index_dir
                    .file_name()
                    .and_then(AnalyticsConfig::value_from_path_component)
                    .is_none_or(|index| !matches(&index))
            }) {
                continue;
            }

            let events_dir = index_dir.join("events");
            events_dirs.push((index_dir, events_dir));
        }

        events_dirs.sort_by(|left, right| left.0.cmp(&right.0));
        for (_, events_dir) in &events_dirs {
            writer::preflight_insight_events_purge(events_dir)?;
        }
        Ok(events_dirs)
    }

    /// Start the background flush loop. Should be spawned as a tokio task.
    pub async fn run_flush_loop(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(
            self.config.flush_interval_secs,
        ));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        #[cfg(any(test, feature = "test-support"))]
        self.periodic_flush_loop_started.notify_one();
        loop {
            tokio::select! {
                _ = ticker.tick() => {},
                _ = self.flush_requested.notified() => {},
                _ = self.shutdown.notified() => {
                    self.drain_native_work().await;
                    let collector = Arc::clone(&self);
                    // Admission is closed and drained; only the shutdown owner writes now.
                    run_native(move || collector.flush_all()).await
                        .expect("analytics shutdown flush worker failed");
                    break;
                }
            }
            if let Ok(work) = self.reserve_native_work() {
                let collector = Arc::clone(&self);
                if let Err(error) = work.run(move || collector.run_periodic_flush_pass()).await {
                    tracing::error!(%error, "analytics flush worker failed");
                }
            }
        }
    }

    /// Close native admission; the shutdown owner drains workers before its final flush.
    pub fn shutdown(&self) {
        self.native_work.close();
        self.shutdown.notify_one();
    }

    /// TODO: Document AnalyticsCollector.analytics_metrics_snapshot.
    pub fn analytics_metrics_snapshot(&self) -> AnalyticsMetricsSnapshot {
        let flush_samples: Vec<f64> = {
            let samples = self.flush_latency_ms_samples.lock().unwrap();
            samples.iter().copied().collect()
        };
        let rollup_samples: Vec<f64> = {
            let samples = self.rollup_latency_ms_samples.lock().unwrap();
            samples.iter().copied().collect()
        };
        AnalyticsMetricsSnapshot {
            accepted_events_total: self.accepted_events_total.load(Ordering::Relaxed),
            dropped_events_total: self.dropped_events_total.load(Ordering::Relaxed),
            flush_latency_p99_ms: percentile_99(&flush_samples),
            rollup_windows_generated_total: self
                .rollup_windows_generated_total
                .load(Ordering::Relaxed),
            rollup_events_generated_total: self
                .rollup_events_generated_total
                .load(Ordering::Relaxed),
            rollup_latest_nonempty_window_end_ms: self
                .rollup_latest_nonempty_window_end_ms
                .load(Ordering::Relaxed),
            soak_marker_first_event_timestamp_ms: self
                .soak_marker_first_event_timestamp_ms
                .load(Ordering::Relaxed),
            rollup_generation_latency_p99_ms: percentile_99(&rollup_samples),
        }
    }

    /// Records latency for one rollup window generated by the running server.
    pub fn record_rollup_generation_sample(
        &self,
        sample_ms: f64,
        event_count: i64,
        window_end_ms: i64,
    ) {
        self.rollup_windows_generated_total
            .fetch_add(1, Ordering::Relaxed);
        if event_count > 0 {
            self.rollup_events_generated_total
                .fetch_add(event_count as u64, Ordering::Relaxed);
            self.rollup_latest_nonempty_window_end_ms
                .store(window_end_ms, Ordering::Relaxed);
        }
        let mut samples = self.rollup_latency_ms_samples.lock().unwrap();
        if samples.len() >= FLUSH_LATENCY_SAMPLE_CAP {
            samples.pop_front();
        }
        samples.push_back(sample_ms);
    }

    /// Evict queryID entries older than 1 hour.
    fn evict_old_query_ids(&self) {
        let cutoff = chrono::Utc::now().timestamp_millis() - 3_600_000;
        self.search_mutation
            .lock()
            .unwrap()
            .query_ids
            .retain(|_, v| v.timestamp_ms > cutoff);
    }

    fn record_flush_latency_sample(&self, sample_ms: f64) {
        let mut samples = self.flush_latency_ms_samples.lock().unwrap();
        if samples.len() >= FLUSH_LATENCY_SAMPLE_CAP {
            samples.pop_front();
        }
        samples.push_back(sample_ms);
    }

    fn record_soak_marker_event_if_match(&self, user_token: &str) {
        let Some(marker_user_token) = self.soak_marker_user_token.as_deref() else {
            return;
        };
        if user_token != marker_user_token {
            return;
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let _ = self.soak_marker_first_event_timestamp_ms.compare_exchange(
            0,
            now_ms,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

fn percentile_99(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let last_idx = sorted.len() - 1;
    let idx = ((last_idx as f64) * 0.99).ceil() as usize;
    sorted[idx.min(last_idx)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::schema::SearchEvent;
    use crate::analytics::AnalyticsQueryEngine;
    use tempfile::TempDir;

    #[test]
    fn changed_profile_identities_leave_all_events_for_a_safe_retry() {
        let tmp = TempDir::new().unwrap();
        let collector = AnalyticsCollector::new(test_config(&tmp));
        let event = |token: &str| {
            serde_json::from_value::<InsightEvent>(serde_json::json!({"eventType":"view", "eventName":"Viewed", "index":"products", "userToken":token, "authenticatedUserToken":"A/B", "objectIDs":["a"]})).unwrap()
        };
        collector.record_insight(event("anon-first"));
        collector.flush_all();
        let tokens = collector.user_tokens_for_purge("A/B").unwrap();
        collector.record_insight(event("anon-late"));
        let result = collector.purge_user_token_with_profile_tokens("A/B", &tokens);
        assert!(
            result.is_err(),
            "an unlocked anonymous profile must cause 0 erased events, not 2"
        );
        let tokens = collector.user_tokens_for_purge("A/B").unwrap();
        assert!(
            tokens.contains("anon-first") && tokens.contains("anon-late"),
            "retry must still discover both identities, not 0"
        );
        assert_eq!(
            collector
                .purge_user_token_with_profile_tokens("A/B", &tokens)
                .unwrap(),
            2
        );
        assert_eq!(collector.purge_user_token("A/B").unwrap(), 0);
    }

    fn test_config(temp_dir: &TempDir) -> AnalyticsConfig {
        AnalyticsConfig {
            enabled: true,
            data_dir: temp_dir.path().to_path_buf(),
            flush_interval_secs: 60,
            flush_size: 100,
            retention_days: 90,
        }
    }

    /// TODO: Document test_event.
    fn test_event(
        timestamp_ms: i64,
        index: &str,
        event_type: &str,
        event_name: &str,
        http_code: u16,
    ) -> DebugEvent {
        DebugEvent {
            received_at_ms: None,
            timestamp_ms,
            index: index.to_string(),
            event_type: event_type.to_string(),
            event_subtype: None,
            event_name: event_name.to_string(),
            user_token: "user-1".to_string(),
            authenticated_user_token: None,
            object_ids: vec!["obj-1".to_string()],
            filters: None,
            object_data: None,
            http_code,
            validation_errors: if http_code == 200 {
                vec![]
            } else {
                vec!["validation failed".to_string()]
            },
        }
    }

    fn insight_event(user_token: &str) -> InsightEvent {
        InsightEvent {
            received_at_ms: None,
            event_type: "view".to_string(),
            event_subtype: None,
            event_name: "Viewed".to_string(),
            index: "products".to_string(),
            user_token: user_token.to_string(),
            authenticated_user_token: None,
            query_id: None,
            object_ids: vec![format!("object-{user_token}")],
            object_ids_alt: vec![],
            filters: None,
            object_data: None,
            positions: None,
            timestamp: Some(chrono::Utc::now().timestamp_millis()),
            value: None,
            currency: None,
            interleaving_team: None,
        }
    }

    fn search_event(index_name: &str, query_id: &str) -> SearchEvent {
        SearchEvent {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            query: "query".to_string(),
            query_id: Some(query_id.to_string()),
            index_name: index_name.to_string(),
            nb_hits: 1,
            processing_time_ms: 1,
            user_token: Some("user-1".to_string()),
            user_ip: None,
            filters: None,
            facets: None,
            analytics_tags: None,
            page: 0,
            hits_per_page: 20,
            has_results: true,
            country: None,
            region: None,
            experiment_id: None,
            variant_id: None,
            assignment_method: None,
        }
    }

    fn purge_index(collector: &AnalyticsCollector, config: &AnalyticsConfig, index_name: &str) {
        let quarantine = config.data_dir.join(format!(".{index_name}-delete-test"));
        collector
            .stage_index_deletion(index_name, &quarantine)
            .expect("stage index deletion");
        if let Some(index_data_dir) = collector.index_data_dir.get() {
            std::fs::remove_dir_all(index_data_dir.join(index_name))
                .expect("remove physical index before committed analytics cleanup");
        }
        collector
            .finish_index_deletion(index_name, &quarantine)
            .expect("finish index deletion");
    }

    #[tokio::test]
    async fn analytics_delete_removes_real_and_buffered_data_without_touching_other_indexes() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = test_config(&temp_dir);
        let collector = AnalyticsCollector::new(config.clone());

        collector.record_search(search_event("delete-me", "delete-flushed"));
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            index: "delete-me".to_string(),
            ..insight_event("delete-user")
        });
        collector.record_search(search_event("keep-me", "keep-flushed"));
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            index: "keep-me".to_string(),
            ..insight_event("keep-user")
        });
        collector.flush_all();

        let deleted_rollup = config
            .rollups_dir("delete-me", "1day")
            .join("deleted.parquet");
        std::fs::create_dir_all(deleted_rollup.parent().unwrap()).unwrap();
        std::fs::write(&deleted_rollup, b"deleted rollup").unwrap();
        let retained_rollup = config
            .rollups_dir("keep-me", "1day")
            .join("retained.parquet");
        std::fs::create_dir_all(retained_rollup.parent().unwrap()).unwrap();
        std::fs::write(&retained_rollup, b"retained rollup").unwrap();
        collector.record_debug_event(test_event(1, "delete-me", "search", "deleted", 200));
        collector.record_debug_event(test_event(2, "keep-me", "search", "retained", 200));

        collector.record_search(search_event("delete-me", "delete-buffered"));
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            index: "delete-me".to_string(),
            ..insight_event("delete-buffered-user")
        });
        collector.record_search(search_event("keep-me", "keep-buffered"));

        let quarantine = config.data_dir.join(".delete-me-delete-test");
        collector
            .stage_index_deletion("delete-me", &quarantine)
            .expect("stage index deletion");
        collector.record_search(search_event("delete-me", "delete-late"));
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            index: "delete-me".to_string(),
            ..insight_event("delete-late-user")
        });
        collector.record_debug_event(test_event(3, "delete-me", "search", "late", 200));
        collector.flush_all();
        let hour_end = chrono::Utc::now().timestamp_millis().div_euclid(3_600_000) * 3_600_000;
        assert!(collector
            .flush_rollup_window_with_event_count(
                "delete-me",
                "1hour",
                hour_end - 3_600_000,
                hour_end,
            )
            .unwrap_err()
            .contains("pending deletion"));
        collector
            .finish_index_deletion("delete-me", &quarantine)
            .expect("finish index deletion");
        assert_eq!(collector.deleting_index_count(), 0);

        assert!(
            !config
                .target_artifact_paths("delete-me")
                .index_root
                .exists(),
            "deleted analytics must not be recreated by a buffered flush"
        );
        assert!(
            config.target_artifact_paths("keep-me").index_root.exists(),
            "exact-index purge must preserve the control index"
        );
        assert!(collector.lookup_query_id("delete-flushed").is_none());
        assert!(collector.lookup_query_id("delete-buffered").is_none());
        assert!(collector.lookup_query_id("delete-late").is_none());
        assert!(collector.lookup_query_id("keep-flushed").is_some());
        assert!(collector.lookup_query_id("keep-buffered").is_some());
        assert!(collector
            .get_debug_events(10, Some("delete-me"), None, None, None, None)
            .is_empty());
        assert_eq!(
            collector
                .get_debug_events(10, Some("keep-me"), None, None, None, None)
                .len(),
            1
        );
        assert!(retained_rollup.exists(), "control rollup must be preserved");

        let searches = AnalyticsQueryEngine::new(config.clone())
            .query_searches("keep-me", "SELECT COUNT(*) AS count FROM searches")
            .await
            .expect("query retained searches");
        assert_eq!(searches[0]["count"], serde_json::json!(2));
        let insights = AnalyticsQueryEngine::new(config)
            .query_events("keep-me", "SELECT COUNT(*) AS count FROM events")
            .await
            .expect("query retained insights");
        assert_eq!(insights[0]["count"], serde_json::json!(1));

        collector.activate_index("delete-me");
        collector.record_search(search_event("delete-me", "recreated"));
        collector.flush_searches();
        assert!(collector.lookup_query_id("recreated").is_some());
    }

    #[test]
    fn analytics_delete_restart_rejects_late_ingress_until_exact_recreate() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = test_config(&temp_dir);
        let index_data_dir = temp_dir.path().join("indexes");
        std::fs::create_dir_all(&index_data_dir).unwrap();
        let collector = AnalyticsCollector::new(config.clone());
        collector.bind_index_data_dir(index_data_dir.clone());

        collector.record_search(search_event("deleted", "late"));
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            index: "deleted".to_string(),
            ..insight_event("late")
        });
        collector.record_debug_event(test_event(1, "deleted", "search", "late", 200));
        collector.flush_all();
        assert!(!config.target_artifact_paths("deleted").index_root.exists());
        assert!(collector.lookup_query_id("late").is_none());
        assert!(collector
            .get_debug_events(10, Some("deleted"), None, None, None, None)
            .is_empty());

        std::fs::create_dir_all(index_data_dir.join("deleted")).unwrap();
        collector.activate_index("deleted");
        collector.record_search(search_event("deleted", "recreated"));
        collector.flush_searches();
        assert!(config.target_artifact_paths("deleted").index_root.exists());
    }

    #[test]
    fn analytics_delete_blocks_taken_search_batch_from_post_stage_write() {
        use std::sync::{mpsc, Barrier};
        use std::time::Duration;

        let temp_dir = TempDir::new().expect("temp dir");
        let config = test_config(&temp_dir);
        let collector = AnalyticsCollector::new(config.clone());
        let index_data_dir = temp_dir.path().join("indexes");
        std::fs::create_dir_all(index_data_dir.join("delete-me")).unwrap();
        collector.bind_index_data_dir(index_data_dir);
        collector.record_search(search_event("delete-me", "inflight"));

        let flush_taken = Arc::new(Barrier::new(2));
        let release_flush = Arc::new(Barrier::new(2));
        let hook_taken = Arc::clone(&flush_taken);
        let hook_release = Arc::clone(&release_flush);
        *collector.search_flush_after_take_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_taken.wait();
            hook_release.wait();
        }));
        let flush_collector = Arc::clone(&collector);
        let flush_thread = std::thread::spawn(move || flush_collector.flush_searches());
        flush_taken.wait();

        let purge_attempted = Arc::new(Barrier::new(2));
        let hook_attempted = Arc::clone(&purge_attempted);
        *collector.index_purge_before_lock_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_attempted.wait();
        }));
        let (purge_tx, purge_rx) = mpsc::channel();
        let purge_collector = Arc::clone(&collector);
        let purge_config = config.clone();
        let purge_thread = std::thread::spawn(move || {
            purge_index(&purge_collector, &purge_config, "delete-me");
            purge_tx.send(()).unwrap();
        });
        purge_attempted.wait();
        purge_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("purge must commit while the pre-admitted flush is paused");

        release_flush.wait();
        flush_thread.join().unwrap();
        purge_thread.join().unwrap();
        collector.flush_all();
        assert!(!config
            .target_artifact_paths("delete-me")
            .index_root
            .exists());
    }

    #[test]
    fn analytics_delete_blocks_taken_insight_batch_from_post_stage_write() {
        use std::sync::{mpsc, Barrier};
        use std::time::Duration;

        let temp_dir = TempDir::new().expect("temp dir");
        let config = test_config(&temp_dir);
        let collector = AnalyticsCollector::new(config.clone());
        let index_data_dir = temp_dir.path().join("indexes");
        std::fs::create_dir_all(index_data_dir.join("delete-me")).unwrap();
        collector.bind_index_data_dir(index_data_dir);
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            index: "delete-me".to_string(),
            ..insight_event("inflight")
        });

        let flush_taken = Arc::new(Barrier::new(2));
        let release_flush = Arc::new(Barrier::new(2));
        let hook_taken = Arc::clone(&flush_taken);
        let hook_release = Arc::clone(&release_flush);
        *collector.insight_flush_after_take_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_taken.wait();
            hook_release.wait();
        }));
        let flush_collector = Arc::clone(&collector);
        let flush_thread = std::thread::spawn(move || flush_collector.flush_insights());
        flush_taken.wait();

        let purge_attempted = Arc::new(Barrier::new(2));
        let hook_attempted = Arc::clone(&purge_attempted);
        *collector.index_purge_before_lock_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_attempted.wait();
        }));
        let (purge_tx, purge_rx) = mpsc::channel();
        let purge_collector = Arc::clone(&collector);
        let purge_config = config.clone();
        let purge_thread = std::thread::spawn(move || {
            purge_index(&purge_collector, &purge_config, "delete-me");
            purge_tx.send(()).unwrap();
        });
        purge_attempted.wait();
        purge_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("purge must commit while the pre-admitted flush is paused");

        release_flush.wait();
        flush_thread.join().unwrap();
        purge_thread.join().unwrap();
        collector.flush_all();
        assert!(!config
            .target_artifact_paths("delete-me")
            .index_root
            .exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn user_purge_waits_for_inflight_flush_and_prevents_resurrection() {
        use std::sync::{mpsc, Barrier};
        use std::time::Duration;

        let temp_dir = TempDir::new().expect("temp dir");
        let config = test_config(&temp_dir);
        let collector = AnalyticsCollector::new(config.clone());
        collector.record_insight(insight_event("delete-me"));
        collector.record_insight(insight_event("safe-user"));

        let flush_reached_barrier = Arc::new(Barrier::new(2));
        let release_flush_barrier = Arc::new(Barrier::new(2));
        let hook_reached = Arc::clone(&flush_reached_barrier);
        let hook_release = Arc::clone(&release_flush_barrier);
        *collector.insight_flush_after_take_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_reached.wait();
            hook_release.wait();
        }));

        let flush_collector = Arc::clone(&collector);
        let flush_thread = std::thread::spawn(move || flush_collector.flush_insights());
        flush_reached_barrier.wait();

        let (purge_done_tx, purge_done_rx) = mpsc::channel();
        let purge_attempted_barrier = Arc::new(Barrier::new(2));
        let hook_attempted = Arc::clone(&purge_attempted_barrier);
        *collector.insight_purge_before_lock_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_attempted.wait();
        }));
        let purge_collector = Arc::clone(&collector);
        let purge_thread = std::thread::spawn(move || {
            let result = purge_collector.purge_user_token("delete-me");
            purge_done_tx.send(result).unwrap();
        });
        purge_attempted_barrier.wait();
        assert!(
            purge_done_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "purge must wait while the taken insight batch is still publishing"
        );

        release_flush_barrier.wait();
        flush_thread.join().unwrap();
        let removed = purge_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("purge should finish after flush publication")
            .unwrap();
        purge_thread.join().unwrap();
        assert_eq!(removed, 1);

        let rows = crate::analytics::AnalyticsQueryEngine::new(config)
            .query_events(
                "products",
                "SELECT user_token, COUNT(*) AS count FROM events GROUP BY user_token ORDER BY user_token",
            )
            .await
            .unwrap();
        assert!(
            !rows
                .iter()
                .any(|row| row.get("user_token") == Some(&serde_json::json!("delete-me"))),
            "deleted user resurrected after the in-flight flush: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.get("user_token") == Some(&serde_json::json!("safe-user"))),
            "non-target control event was lost: {rows:?}"
        );
    }

    #[test]
    fn get_debug_events_filters_by_index() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_debug_event(test_event(100, "products", "search", "prod-old", 200));
        collector.record_debug_event(test_event(200, "users", "search", "users", 200));
        collector.record_debug_event(test_event(300, "products", "click", "prod-new", 200));

        let events = collector.get_debug_events(10, Some("products"), None, None, None, None);

        let names: Vec<String> = events.into_iter().map(|e| e.event_name).collect();
        assert_eq!(names, vec!["prod-new".to_string(), "prod-old".to_string()]);
    }

    #[test]
    fn get_debug_events_filters_by_event_type() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_debug_event(test_event(100, "products", "search", "search-old", 200));
        collector.record_debug_event(test_event(200, "products", "click", "click", 200));
        collector.record_debug_event(test_event(300, "products", "search", "search-new", 200));

        let events = collector.get_debug_events(10, None, Some("search"), None, None, None);

        let names: Vec<String> = events.into_iter().map(|e| e.event_name).collect();
        assert_eq!(
            names,
            vec!["search-new".to_string(), "search-old".to_string()]
        );
    }

    /// TODO: Document get_debug_events_filters_by_status_ok_and_error.
    #[test]
    fn get_debug_events_filters_by_status_ok_and_error() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_debug_event(test_event(100, "products", "search", "ok", 200));
        collector.record_debug_event(test_event(200, "products", "search", "bad-request", 400));
        collector.record_debug_event(test_event(300, "products", "search", "server-error", 500));

        let ok_events = collector.get_debug_events(10, None, None, Some("ok"), None, None);
        let error_events = collector.get_debug_events(10, None, None, Some("error"), None, None);

        let ok_names: Vec<String> = ok_events.into_iter().map(|e| e.event_name).collect();
        let error_names: Vec<String> = error_events.into_iter().map(|e| e.event_name).collect();
        assert_eq!(ok_names, vec!["ok".to_string()]);
        assert_eq!(
            error_names,
            vec!["server-error".to_string(), "bad-request".to_string()]
        );
    }

    #[test]
    fn get_debug_events_filters_by_timestamp_window() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_debug_event(test_event(100, "products", "search", "old", 200));
        collector.record_debug_event(test_event(200, "products", "search", "inside", 200));
        collector.record_debug_event(test_event(300, "products", "search", "new", 200));

        let events = collector.get_debug_events(10, None, None, None, Some(150), Some(250));

        let names: Vec<String> = events.into_iter().map(|e| e.event_name).collect();
        assert_eq!(names, vec!["inside".to_string()]);
    }

    #[test]
    fn get_debug_events_applies_limit_after_filtering() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_debug_event(test_event(100, "products", "search", "one", 200));
        collector.record_debug_event(test_event(200, "products", "search", "two", 200));
        collector.record_debug_event(test_event(300, "products", "search", "three", 200));

        let events = collector.get_debug_events(2, Some("products"), None, None, None, None);

        let names: Vec<String> = events.into_iter().map(|e| e.event_name).collect();
        assert_eq!(names, vec!["three".to_string(), "two".to_string()]);
    }

    /// TODO: Document get_debug_events_returns_reverse_chronological_order.
    #[test]
    fn get_debug_events_returns_reverse_chronological_order() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_debug_event(test_event(100, "products", "search", "first", 200));
        collector.record_debug_event(test_event(200, "products", "search", "second", 200));
        collector.record_debug_event(test_event(300, "products", "search", "third", 200));

        let events = collector.get_debug_events(10, None, None, None, None, None);

        let names: Vec<String> = events.into_iter().map(|e| e.event_name).collect();
        assert_eq!(
            names,
            vec![
                "third".to_string(),
                "second".to_string(),
                "first".to_string()
            ]
        );
    }

    /// TODO: Document analytics_metrics_snapshot_tracks_accepted_events_and_flush_latency.
    #[test]
    fn analytics_metrics_snapshot_tracks_accepted_events_and_flush_latency() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_search(SearchEvent {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            query: "laptop".to_string(),
            query_id: None,
            index_name: "products".to_string(),
            nb_hits: 1,
            processing_time_ms: 5,
            user_token: Some("user-1".to_string()),
            user_ip: None,
            filters: None,
            facets: None,
            analytics_tags: None,
            page: 0,
            hits_per_page: 20,
            has_results: true,
            country: None,
            region: None,
            experiment_id: None,
            variant_id: None,
            assignment_method: None,
        });

        collector.flush_all();
        collector.record_rollup_generation_sample(123.0, 7, 3_600_000);
        let snapshot = collector.analytics_metrics_snapshot();
        assert_eq!(snapshot.accepted_events_total, 1);
        assert_eq!(snapshot.dropped_events_total, 0);
        assert!(
            snapshot.flush_latency_p99_ms >= 0.0,
            "flush latency p99 should be recorded"
        );
        assert_eq!(snapshot.rollup_windows_generated_total, 1);
        assert_eq!(snapshot.rollup_events_generated_total, 7);
        assert_eq!(snapshot.rollup_latest_nonempty_window_end_ms, 3_600_000);
        assert_eq!(snapshot.soak_marker_first_event_timestamp_ms, 0);
        assert!(
            snapshot.rollup_generation_latency_p99_ms >= 123.0,
            "rollup generation p99 should be recorded"
        );
    }

    /// TODO: Document rollup_boundary_metric_only_tracks_nonempty_windows.
    #[test]
    fn rollup_boundary_metric_only_tracks_nonempty_windows() {
        let temp_dir = TempDir::new().expect("temp dir");
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_rollup_generation_sample(10.0, 0, 7_200_000);
        assert_eq!(
            collector
                .analytics_metrics_snapshot()
                .rollup_latest_nonempty_window_end_ms,
            0
        );

        collector.record_rollup_generation_sample(12.0, 2, 10_800_000);
        assert_eq!(
            collector
                .analytics_metrics_snapshot()
                .rollup_latest_nonempty_window_end_ms,
            10_800_000
        );
    }

    /// TODO: Document soak_marker_metric_tracks_first_matching_insight_event.
    #[test]
    fn soak_marker_metric_tracks_first_matching_insight_event() {
        let temp_dir = TempDir::new().expect("temp dir");
        let marker_token = "soak-marker-test-token";
        unsafe {
            std::env::set_var("FLAPJACK_LOADTEST_SOAK_MARKER_USER_TOKEN", marker_token);
        }
        let collector = AnalyticsCollector::new(test_config(&temp_dir));
        collector.record_insight(InsightEvent {
            received_at_ms: None,
            event_type: "click".to_string(),
            event_subtype: None,
            event_name: "control-event".to_string(),
            index: "products".to_string(),
            user_token: "someone-else".to_string(),
            authenticated_user_token: None,
            query_id: Some("0123456789abcdef0123456789abcdef".to_string()),
            object_ids: vec!["obj-1".to_string()],
            object_ids_alt: vec![],
            filters: None,
            object_data: None,
            positions: Some(vec![1]),
            timestamp: Some(chrono::Utc::now().timestamp_millis()),
            value: None,
            currency: None,
            interleaving_team: None,
        });
        let before = collector
            .analytics_metrics_snapshot()
            .soak_marker_first_event_timestamp_ms;
        assert_eq!(before, 0);

        collector.record_insight(InsightEvent {
            received_at_ms: None,
            event_type: "click".to_string(),
            event_subtype: None,
            event_name: "marker".to_string(),
            index: "products".to_string(),
            user_token: marker_token.to_string(),
            authenticated_user_token: None,
            query_id: Some("fedcba9876543210fedcba9876543210".to_string()),
            object_ids: vec!["obj-1".to_string()],
            object_ids_alt: vec![],
            filters: None,
            object_data: None,
            positions: Some(vec![1]),
            timestamp: Some(chrono::Utc::now().timestamp_millis()),
            value: None,
            currency: None,
            interleaving_team: None,
        });
        let first = collector
            .analytics_metrics_snapshot()
            .soak_marker_first_event_timestamp_ms;
        assert!(
            first > 0,
            "expected first matching marker insight event timestamp"
        );

        collector.record_insight(InsightEvent {
            received_at_ms: None,
            event_type: "click".to_string(),
            event_subtype: None,
            event_name: "marker-again".to_string(),
            index: "products".to_string(),
            user_token: marker_token.to_string(),
            authenticated_user_token: None,
            query_id: Some("00112233445566778899aabbccddeeff".to_string()),
            object_ids: vec!["obj-2".to_string()],
            object_ids_alt: vec![],
            filters: None,
            object_data: None,
            positions: Some(vec![1]),
            timestamp: Some(chrono::Utc::now().timestamp_millis()),
            value: None,
            currency: None,
            interleaving_team: None,
        });
        let after = collector
            .analytics_metrics_snapshot()
            .soak_marker_first_event_timestamp_ms;
        assert_eq!(after, first);

        unsafe {
            std::env::remove_var("FLAPJACK_LOADTEST_SOAK_MARKER_USER_TOKEN");
        }
    }

    #[tokio::test]
    async fn periodic_flush_completion_waits_for_real_parquet_publication() {
        let root = TempDir::new().unwrap();
        let config = test_config(&root);
        let collector = AnalyticsCollector::new(config.clone());
        collector.record_insight(insight_event("publication"));
        let mut completion = collector.subscribe_periodic_flush_completion_for_test();
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let hook_entered = entered.clone();
        let hook_release = release.clone();
        *collector.insight_flush_after_take_hook.lock().unwrap() = Some(Arc::new(move || {
            hook_entered.wait();
            hook_release.wait();
        }));
        let flushing = collector.clone();
        let worker = std::thread::spawn(move || flushing.run_periodic_flush_pass());
        entered.wait();
        let completed_before_publication = completion.has_changed().unwrap();
        release.wait();
        worker.join().unwrap();
        assert!(
            !completed_before_publication,
            "an observer must remain pending while Parquet publication is held"
        );
        assert!(completion.has_changed().unwrap());
        assert_eq!(*completion.borrow_and_update(), 1);
        let rows = AnalyticsQueryEngine::new(config)
            .query_events("products", "SELECT event_type FROM events")
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "completion must follow actual persisted data"
        );
    }
    include!("collector_durability_tests.rs");
}
