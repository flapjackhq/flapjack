use crate::index::document::DocumentConverter;
use crate::index::manager::Route;
use once_cell::sync::Lazy;
use prometheus::{
    core::Collector, proto::MetricFamily, HistogramOpts, HistogramVec, IntCounterVec, Opts,
};
#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tantivy::Searcher;

const QUERY_PHASE_METRIC_NAME: &str = "flapjack_query_phase_seconds";
const QUERY_PHASE_METRIC_HELP: &str = "Query executor phase duration in seconds";

const PHASE_NAMES: [&str; 6] = [
    "prepare",
    "collect",
    "rank",
    "fetch",
    "facet_extract",
    "unattributed",
];
const EXECUTION_PATH_NAMES: [&str; 5] = [
    "relevance",
    "relevance_facets",
    "sort_fast",
    "sort_fallback",
    "count_only",
];

/// Ranked executions per route; collector routes are labelled by reason.
static RANKING_ROUTES: Lazy<IntCounterVec> = Lazy::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "flapjack_ranking_route_total",
            "Ranked query executions per ranking route (collector routes by reason)",
        ),
        &["route"],
    )
    .expect("ranking route counter should be constructible");
    for route in Route::ALL {
        counter.with_label_values(&[route.as_str()]);
    }
    counter
});

/// Second executions, with bounded labels from the reuse admission decision.
static SECOND_RUNS: Lazy<IntCounterVec> = Lazy::new(|| {
    IntCounterVec::new(
        Opts::new(
            "flapjack_search_second_run_total",
            "Second-run attempts by path and admission reason",
        ),
        &["path", "reason"],
    )
    .expect("second-run counter should be constructible")
});

static SECOND_RUN_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "flapjack_search_second_run_seconds",
            "Second-run attempt duration including parsing",
        ),
        &["path", "reason"],
    )
    .expect("second-run duration histogram should be constructible")
});

#[cfg(test)]
thread_local! {
    static SECOND_RUN_CAPTURE: RefCell<Option<Vec<(bool, &'static str)>>> = const { RefCell::new(None) };
}

#[must_use = "Keep the timer alive until the second execution finishes"]
pub(crate) fn observe_second_run(reused: bool, reason: &'static str) -> prometheus::HistogramTimer {
    SECOND_RUNS
        .with_label_values(&[if reused { "short" } else { "full" }, reason])
        .inc();
    #[cfg(test)]
    SECOND_RUN_CAPTURE.with(|events| {
        if let Some(events) = events.borrow_mut().as_mut() {
            events.push((reused, reason));
        }
    });
    SECOND_RUN_SECONDS
        .with_label_values(&[if reused { "short" } else { "full" }, reason])
        .start_timer()
}

#[cfg(test)]
pub(crate) fn capture_second_runs<T>(run: impl FnOnce() -> T) -> (T, Vec<(bool, &'static str)>) {
    SECOND_RUN_CAPTURE.with(|events| {
        assert!(
            events.borrow_mut().replace(Vec::new()).is_none(),
            "second-run captures must not nest"
        )
    });
    let result = run();
    let events = SECOND_RUN_CAPTURE.with(|events| {
        events
            .borrow_mut()
            .take()
            .expect("active second-run capture")
    });
    (result, events)
}

/// Bounded labels for unsuccessful count/walk attempts and collector bypasses.
/// These count executor decisions, including second runs, not HTTP requests.
#[derive(Clone, Copy)]
pub(crate) enum CollectorFallback {
    UnsupportedQuery,
    MissingCoverage,
    EstimatesDisabled,
    UnsupportedWalk,
    InsufficientSample,
    UnsupportedMembership,
    StaticOrderUnready,
    ReserveOverShare,
    StartupOverShare,
    AbortedSegmentUnproved,
    NativeTagsCheaper,
    FacetBypass,
    NotTagged,
    DistinctBypass,
}
impl CollectorFallback {
    const ALL: [Self; 14] = [
        Self::UnsupportedQuery,
        Self::MissingCoverage,
        Self::EstimatesDisabled,
        Self::UnsupportedWalk,
        Self::InsufficientSample,
        Self::UnsupportedMembership,
        Self::StaticOrderUnready,
        Self::ReserveOverShare,
        Self::StartupOverShare,
        Self::AbortedSegmentUnproved,
        Self::NativeTagsCheaper,
        Self::FacetBypass,
        Self::NotTagged,
        Self::DistinctBypass,
    ];
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedQuery => "unsupported_query",
            Self::MissingCoverage => "missing_coverage",
            Self::EstimatesDisabled => "estimates_disabled",
            Self::UnsupportedWalk => "unsupported_walk",
            Self::InsufficientSample => "insufficient_sample",
            Self::UnsupportedMembership => "unsupported_membership",
            Self::StaticOrderUnready => "static_order_unready",
            Self::ReserveOverShare => "reserve_over_share",
            Self::StartupOverShare => "startup_over_share",
            Self::AbortedSegmentUnproved => "aborted_segment_unproved",
            Self::NativeTagsCheaper => "native_tags_cheaper",
            Self::FacetBypass => "facet_bypass",
            Self::NotTagged => "not_tagged",
            Self::DistinctBypass => "distinct_bypass",
        }
    }
    pub(crate) fn record(self) {
        COLLECTOR_FALLBACKS
            .with_label_values(&[self.as_str()])
            .inc();
    }
}
static COLLECTOR_FALLBACKS: Lazy<IntCounterVec> = Lazy::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "flapjack_search_collector_fallback_total",
            "Bounded ranking fallbacks and collector bypasses by reason, per executor decision",
        ),
        &["reason"],
    )
    .expect("collector fallback counter should be constructible");
    for reason in CollectorFallback::ALL {
        counter.with_label_values(&[reason.as_str()]);
    }
    counter
});

static SEARCH_STOPS: Lazy<IntCounterVec> = Lazy::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "flapjack_search_stop",
            "Searches stopped after a spread count",
        ),
        &["reason"],
    )
    .expect("search-stop counter should be constructible");
    counter.with_label_values(&["sample"]);
    counter
});
pub(crate) fn observe_search_sample() {
    SEARCH_STOPS.with_label_values(&["sample"]).inc();
}

static QUERY_PHASE_CLOCK: Lazy<Instant> = Lazy::new(Instant::now);
static SEARCHER_GENERATIONS: Lazy<SearcherGenerationTracker<DocumentConverter>> =
    Lazy::new(SearcherGenerationTracker::default);
static QUERY_PHASE_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(QUERY_PHASE_METRIC_NAME, QUERY_PHASE_METRIC_HELP),
        &["phase", "execution_path"],
    )
    .expect("query phase histogram should be constructible");
    for phase in PHASE_NAMES {
        for execution_path in EXECUTION_PATH_NAMES {
            histogram.with_label_values(&[phase, execution_path]);
        }
    }
    histogram
});

/// Time searches slept waiting for a running rank build, by how the wait
/// ended: `built` (the fast route) or `gave_up` (bound reached, build ended
/// without arrays, or job queued behind other builds: the exact ranker).
static RANK_WAIT_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    let opts = HistogramOpts::new(
        "flapjack_rank_wait_seconds",
        "Time searches waited for a running static rank build",
    )
    .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 1.5, 2.0]);
    HistogramVec::new(opts, &["outcome"]).expect("rank wait histogram should be constructible")
});

pub(crate) fn observe_rank_wait(waited: Duration, built: bool) {
    let outcome = if built { "built" } else { "gave_up" };
    RANK_WAIT_SECONDS
        .with_label_values(&[outcome])
        .observe(waited.as_secs_f64());
}

struct TrackedSearcherGeneration<T: ?Sized> {
    index_identity: Weak<T>,
    generation_id: u64,
}

/// Retains one generation per live Flapjack index without keeping unloaded indexes alive.
pub(super) struct SearcherGenerationTracker<T: ?Sized> {
    current_generations: Mutex<HashMap<usize, TrackedSearcherGeneration<T>>>,
}

impl<T: ?Sized> Default for SearcherGenerationTracker<T> {
    fn default() -> Self {
        Self {
            current_generations: Mutex::new(HashMap::new()),
        }
    }
}

impl<T: ?Sized> SearcherGenerationTracker<T> {
    pub(super) fn observe(&self, index_identity: &Arc<T>, generation_id: u64) -> bool {
        let mut generations = self
            .current_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let identity_key = Arc::as_ptr(index_identity) as *const () as usize;
        let weak_identity = Arc::downgrade(index_identity);
        if let Some(current) = generations.get_mut(&identity_key) {
            if Weak::ptr_eq(&current.index_identity, &weak_identity) {
                let cold = generation_id > current.generation_id;
                current.generation_id = current.generation_id.max(generation_id);
                return cold;
            }
        }

        generations.retain(|_, entry| entry.index_identity.strong_count() > 0);
        generations.insert(
            identity_key,
            TrackedSearcherGeneration {
                index_identity: weak_identity,
                generation_id,
            },
        );
        true
    }

    #[cfg(test)]
    pub(super) fn tracked_index_count(&self) -> usize {
        self.current_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
thread_local! {
    static CAPTURED_QUERY_PHASE_REPORTS: RefCell<Option<Vec<QueryPhaseReport>>> =
        const { RefCell::new(None) };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(super) enum QueryExecutionPath {
    Relevance,
    RelevanceFacets,
    SortFast,
    SortFallback,
    CountOnly,
}

impl QueryExecutionPath {
    fn as_str(self) -> &'static str {
        EXECUTION_PATH_NAMES[self as usize]
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::RelevanceFacets,
            2 => Self::SortFast,
            3 => Self::SortFallback,
            4 => Self::CountOnly,
            _ => Self::Relevance,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum QueryPhase {
    Prepare,
    Collect,
    Rank,
    Fetch,
    FacetExtract,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QueryPhaseReport {
    pub prepare_ns: u64,
    pub collect_ns: u64,
    pub rank_ns: u64,
    pub fetch_ns: u64,
    pub facet_extract_ns: u64,
    pub unattributed_ns: u64,
    pub total_ns: u64,
    pub matched_docs: usize,
    pub visited_segments: usize,
    pub candidates_collected: usize,
    pub facet_cardinality: usize,
    pub cold: bool,
    pub execution_path: &'static str,
    /// One bit per `QueryPhase` that was observed, even for 0 ns: a phase
    /// with nothing left to do can be shorter than the clock's resolution.
    pub observed_phases: u8,
    /// `Route::as_str` of the ranked route, or "none" when nothing was ranked
    /// through `execute_global_ranking`.
    pub ranking_route: &'static str,
}

#[cfg(test)]
impl QueryPhaseReport {
    pub(super) fn observed(&self, phase: QueryPhase) -> bool {
        self.observed_phases & (1 << phase as u8) != 0
    }
}

#[derive(Default)]
pub(super) struct QueryPhaseCell {
    execution_lock: Mutex<()>,
    started_ns: AtomicU64,
    prepare_ns: AtomicU64,
    collect_ns: AtomicU64,
    rank_ns: AtomicU64,
    fetch_ns: AtomicU64,
    facet_extract_ns: AtomicU64,
    total_ns: AtomicU64,
    matched_docs: AtomicU64,
    visited_segments: AtomicU64,
    candidates_collected: AtomicU64,
    facet_cardinality: AtomicU64,
    cold: AtomicBool,
    execution_path: AtomicU8,
    observed_phases: AtomicU8,
    ranking_route: AtomicU8,
}

/// Serializes phase attribution for one execute call so overlapping executions
/// sharing a `QueryExecutor` cannot reset, accumulate, or finish each other's
/// counters. The report is finished on drop, keeping report emission inside
/// the serialized section even on early returns and errors.
pub(super) struct QueryPhaseGuard<'a> {
    cell: &'a QueryPhaseCell,
    _execution_lock: MutexGuard<'a, ()>,
}

impl Drop for QueryPhaseGuard<'_> {
    fn drop(&mut self) {
        self.cell.finish();
    }
}

impl QueryPhaseCell {
    pub(super) fn ensure_started(&self) {
        let now_ns = monotonic_ns();
        let _ = self
            .started_ns
            .compare_exchange(0, now_ns, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub(super) fn begin(
        &self,
        index_identity: &Arc<DocumentConverter>,
        searcher: &Searcher,
        execution_path: QueryExecutionPath,
    ) -> QueryPhaseGuard<'_> {
        let execution_lock = self
            .execution_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.total_ns.load(Ordering::Relaxed) > 0 {
            self.reset();
        }
        self.ensure_started();
        let prepare_started_at = Instant::now();
        self.execution_path
            .store(execution_path as u8, Ordering::Relaxed);
        self.visited_segments
            .store(searcher.segment_readers().len() as u64, Ordering::Relaxed);
        let generation_id = searcher.generation().generation_id();
        let cold = SEARCHER_GENERATIONS.observe(index_identity, generation_id);
        self.cold.store(cold, Ordering::Relaxed);
        self.observe(QueryPhase::Prepare, prepare_started_at.elapsed());
        QueryPhaseGuard {
            cell: self,
            _execution_lock: execution_lock,
        }
    }

    pub(super) fn set_execution_path(&self, execution_path: QueryExecutionPath) {
        self.execution_path
            .store(execution_path as u8, Ordering::Relaxed);
    }

    pub(super) fn set_ranking_route(&self, route: Route) {
        self.ranking_route.store(route.code(), Ordering::Relaxed);
        RANKING_ROUTES.with_label_values(&[route.as_str()]).inc();
    }

    pub(super) fn observe(&self, phase: QueryPhase, duration: Duration) {
        let elapsed_ns = duration.as_nanos().min(u64::MAX as u128) as u64;
        self.phase_counter(phase)
            .fetch_add(elapsed_ns, Ordering::Relaxed);
        self.observed_phases
            .fetch_or(1 << phase as u8, Ordering::Relaxed);
    }

    pub(super) fn set_matched_docs(&self, matched_docs: usize) {
        self.matched_docs
            .store(matched_docs as u64, Ordering::Relaxed);
    }

    pub(super) fn set_candidates_collected(&self, candidates_collected: usize) {
        self.candidates_collected
            .store(candidates_collected as u64, Ordering::Relaxed);
    }

    pub(super) fn add_facet_cardinality(&self, facet_cardinality: usize) {
        self.facet_cardinality
            .fetch_add(facet_cardinality as u64, Ordering::Relaxed);
    }

    pub(super) fn finish(&self) {
        let total_ns = monotonic_ns().saturating_sub(self.started_ns.load(Ordering::Relaxed));
        self.total_ns.store(total_ns, Ordering::Relaxed);
        let report = self.report();
        for (phase, duration_ns) in [
            ("prepare", report.prepare_ns),
            ("collect", report.collect_ns),
            ("rank", report.rank_ns),
            ("fetch", report.fetch_ns),
            ("facet_extract", report.facet_extract_ns),
            ("unattributed", report.unattributed_ns),
        ] {
            QUERY_PHASE_SECONDS
                .with_label_values(&[phase, report.execution_path])
                .observe(duration_ns as f64 / 1_000_000_000.0);
        }
        capture_query_phase_report(report);
    }

    pub(super) fn report(&self) -> QueryPhaseReport {
        let prepare_ns = self.prepare_ns.load(Ordering::Relaxed);
        let collect_ns = self.collect_ns.load(Ordering::Relaxed);
        let rank_ns = self.rank_ns.load(Ordering::Relaxed);
        let fetch_ns = self.fetch_ns.load(Ordering::Relaxed);
        let facet_extract_ns = self.facet_extract_ns.load(Ordering::Relaxed);
        let total_ns = self.total_ns.load(Ordering::Relaxed);
        let attributed_ns = prepare_ns
            .saturating_add(collect_ns)
            .saturating_add(rank_ns)
            .saturating_add(fetch_ns)
            .saturating_add(facet_extract_ns);

        QueryPhaseReport {
            prepare_ns,
            collect_ns,
            rank_ns,
            fetch_ns,
            facet_extract_ns,
            unattributed_ns: total_ns.saturating_sub(attributed_ns),
            total_ns,
            matched_docs: self.matched_docs.load(Ordering::Relaxed) as usize,
            visited_segments: self.visited_segments.load(Ordering::Relaxed) as usize,
            candidates_collected: self.candidates_collected.load(Ordering::Relaxed) as usize,
            facet_cardinality: self.facet_cardinality.load(Ordering::Relaxed) as usize,
            cold: self.cold.load(Ordering::Relaxed),
            execution_path: QueryExecutionPath::from_u8(
                self.execution_path.load(Ordering::Relaxed),
            )
            .as_str(),
            observed_phases: self.observed_phases.load(Ordering::Relaxed),
            ranking_route: Route::from_code(self.ranking_route.load(Ordering::Relaxed))
                .map_or("none", Route::as_str),
        }
    }

    fn phase_counter(&self, phase: QueryPhase) -> &AtomicU64 {
        match phase {
            QueryPhase::Prepare => &self.prepare_ns,
            QueryPhase::Collect => &self.collect_ns,
            QueryPhase::Rank => &self.rank_ns,
            QueryPhase::Fetch => &self.fetch_ns,
            QueryPhase::FacetExtract => &self.facet_extract_ns,
        }
    }

    fn reset(&self) {
        self.started_ns.store(0, Ordering::Relaxed);
        for counter in [
            &self.prepare_ns,
            &self.collect_ns,
            &self.rank_ns,
            &self.fetch_ns,
            &self.facet_extract_ns,
            &self.total_ns,
            &self.matched_docs,
            &self.visited_segments,
            &self.candidates_collected,
            &self.facet_cardinality,
        ] {
            counter.store(0, Ordering::Relaxed);
        }
        self.observed_phases.store(0, Ordering::Relaxed);
        self.cold.store(false, Ordering::Relaxed);
        self.ranking_route.store(0, Ordering::Relaxed);
    }
}

pub fn gather_query_phase_metric_families() -> Vec<MetricFamily> {
    QUERY_PHASE_SECONDS
        .collect()
        .into_iter()
        .chain(RANKING_ROUTES.collect())
        .chain(RANK_WAIT_SECONDS.collect())
        .chain(SECOND_RUNS.collect())
        .chain(SECOND_RUN_SECONDS.collect())
        .chain(crate::query::diagnostics::gather())
        .chain(crate::query::variant_gate::gather())
        .chain(SEARCH_STOPS.collect())
        .chain(COLLECTOR_FALLBACKS.collect())
        .filter(|family| !family.get_metric().is_empty())
        .collect()
}

#[cfg(test)]
fn capture_query_phase_report(report: QueryPhaseReport) {
    CAPTURED_QUERY_PHASE_REPORTS.with(|captured| {
        if let Some(reports) = captured.borrow_mut().as_mut() {
            reports.push(report);
        }
    });
}

#[cfg(not(test))]
fn capture_query_phase_report(_report: QueryPhaseReport) {}

#[cfg(test)]
pub(crate) fn capture_query_phase_reports<T>(
    operation: impl FnOnce() -> T,
) -> (T, Vec<QueryPhaseReport>) {
    CAPTURED_QUERY_PHASE_REPORTS.with(|captured| {
        assert!(
            captured.borrow_mut().replace(Vec::new()).is_none(),
            "query phase report captures must not be nested"
        );
    });
    let result = operation();
    let reports = CAPTURED_QUERY_PHASE_REPORTS.with(|captured| {
        captured
            .borrow_mut()
            .take()
            .expect("query phase report capture must be active")
    });
    (result, reports)
}

fn monotonic_ns() -> u64 {
    (QUERY_PHASE_CLOCK.elapsed().as_nanos().min(u64::MAX as u128) as u64).saturating_add(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_attributes_cold_generation_tracking_to_prepare() {
        let fixture = crate::query::executor::parity_fixtures::build_parity_fixture();
        let executor = fixture.executor("");
        let cell = QueryPhaseCell::default();
        drop(cell.begin(
            &executor.converter,
            fixture.searcher(),
            QueryExecutionPath::Relevance,
        ));
        let report = cell.report();
        assert!(report.cold);
        assert!(report.prepare_ns > 0, "cold tracking must be attributed");
        assert_eq!(report.collect_ns, 0);
        assert_eq!(report.rank_ns, 0);
        assert_eq!(report.fetch_ns, 0);
        assert_eq!(report.facet_extract_ns, 0);
        assert_eq!(report.prepare_ns + report.unattributed_ns, report.total_ns);
    }
}
