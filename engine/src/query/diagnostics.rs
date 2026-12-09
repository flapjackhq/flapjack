//! Bounded planning metrics and opt-in, read-only second-run profiling.
//! Variant probes run AFTER the real scorer is built and are timed separately.
use once_cell::sync::Lazy;
use prometheus::{core::Collector, proto::MetricFamily, HistogramOpts, HistogramVec};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use tantivy::query::{BooleanQuery, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

const DURATION_BUCKETS: [f64; 18] = [
    0.000020, 0.000050, 0.000100, 0.000250, 0.000500, 0.001, 0.0025, 0.005, 0.010, 0.025, 0.050,
    0.100, 0.250, 0.500, 1.0, 2.0, 3.0, 5.0,
];
static PLAN: Lazy<HistogramVec> = Lazy::new(|| {
    HistogramVec::new(
    HistogramOpts::new("flapjack_search_pre_executor_seconds", "Only planning phases that ran; route includes wait/dictionary children, dictionary includes typo walks").buckets(DURATION_BUCKETS.to_vec()), &["phase"]).unwrap()
});
static VARIANTS: Lazy<HistogramVec> = Lazy::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "flapjack_search_second_run_variants",
            "Admitted variants per second run, including zero",
        )
        .buckets(vec![
            0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 8.0, 10.0, 15.0, 20.0, 30.0,
        ]),
        &["kind"],
    )
    .unwrap()
});
static COST: Lazy<HistogramVec> = Lazy::new(|| {
    HistogramVec::new(
    HistogramOpts::new("flapjack_search_variant_seconds", "Opt-in measured phases only; collect is an upper bound, not production time: wrapper loses block-max pruning and adds two clock reads per record advance/seek/score operation; changed_probe is extra diagnostic work").buckets(DURATION_BUCKETS.to_vec()), &["kind", "phase"]).unwrap()
});
static IDS: AtomicU64 = AtomicU64::new(1);
type Parts = Rc<RefCell<BTreeMap<&'static str, f64>>>;
thread_local! {
    static CURRENT: RefCell<Option<Parts>> = const { RefCell::new(None) };
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) struct Planning {
    parts: Parts,
    previous: Option<Parts>,
    depth: usize,
}
impl Planning {
    pub(crate) fn start() -> Self {
        let parts = Rc::new(RefCell::new(BTreeMap::new()));
        let previous = CURRENT.with(|v| v.replace(Some(parts.clone())));
        Self {
            parts,
            previous,
            depth: DEPTH.with(|d| d.replace(0)),
        }
    }
}
impl Drop for Planning {
    fn drop(&mut self) {
        CURRENT.with(|v| v.replace(self.previous.take()));
        DEPTH.with(|d| d.set(self.depth));
        for (phase, seconds) in self.parts.borrow().iter() {
            PLAN.with_label_values(&[phase]).observe(*seconds);
        }
    }
}
pub(crate) struct PlanTimer {
    parts: Option<Parts>,
    phase: &'static str,
    depth: usize,
    start: Instant,
}
impl PlanTimer {
    pub(crate) fn start(phase: &'static str) -> Self {
        Self {
            parts: if phase == "typo_walk" && DEPTH.with(|d| d.get()) == 0 {
                None
            } else {
                CURRENT.with(|v| v.borrow().clone())
            },
            depth: DEPTH.with(|d| d.replace(d.get() + 1)),
            phase,
            start: Instant::now(),
        }
    }
}
impl Drop for PlanTimer {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(self.depth));
        if let Some(parts) = &self.parts {
            *parts.borrow_mut().entry(self.phase).or_default() +=
                self.start.elapsed().as_secs_f64();
        }
    }
}
pub(crate) fn next_run() -> u64 {
    IDS.fetch_add(1, Ordering::Relaxed)
}
pub(crate) const KINDS: [&str; 3] = ["split", "pair_join", "whole_join"];
pub(crate) fn admitted(counts: [usize; 3]) {
    for (kind, count) in KINDS.into_iter().zip(counts) {
        VARIANTS.with_label_values(&[kind]).observe(count as f64);
    }
}
pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    if ENABLED.with(|v| v.get()) {
        return true;
    }
    static ENABLE: Lazy<bool> =
        Lazy::new(|| std::env::var("FLAPJACK_QUERY_VARIANT_METRICS").is_ok_and(|v| v == "1"));
    *ENABLE
}
#[cfg(test)]
pub(crate) fn with_variants<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            ENABLED.with(|v| v.set(self.0));
        }
    }
    let _reset = Reset(ENABLED.with(|v| v.replace(true)));
    f()
}
pub(crate) fn gather() -> Vec<MetricFamily> {
    PLAN.collect()
        .into_iter()
        .chain(VARIANTS.collect())
        .chain(COST.collect())
        .collect()
}

/// Kept only by this variant's query, weight and scorers, never a global map.
#[derive(Debug)]
pub(crate) struct Variant {
    id: u64,
    run_id: u64,
    kind: &'static str,
    text: String,
    changed: Mutex<Vec<(Occur, Box<dyn Query>)>>,
    times: [AtomicU64; 4],
    segments: Mutex<BTreeMap<String, &'static str>>,
    observed: AtomicU8,
    probe_errors: AtomicU64,
}
impl Variant {
    pub(crate) fn new(kind: &'static str, text: &str, run_id: u64) -> Arc<Self> {
        Arc::new(Self {
            id: IDS.fetch_add(1, Ordering::Relaxed),
            run_id,
            kind,
            text: text.into(),
            changed: Mutex::new(Vec::new()),
            times: Default::default(),
            segments: Default::default(),
            observed: AtomicU8::new(0),
            probe_errors: AtomicU64::new(0),
        })
    }
    pub(crate) fn changed(&self, occur: Occur, query: &dyn Query) {
        self.changed.lock().unwrap().push((
            if self.kind == "split" {
                Occur::Should
            } else {
                occur
            },
            query.box_clone(),
        ));
    }
    pub(crate) fn fill_changed(&self, query: &dyn Query) {
        let mut changed = self.changed.lock().unwrap();
        if changed.is_empty() {
            changed.push((Occur::Must, query.box_clone()));
        }
    }
    pub(crate) fn wrap(self: &Arc<Self>, query: Box<dyn Query>) -> Box<dyn Query> {
        Box::new(Profiled {
            inner: query,
            profile: self.clone(),
        })
    }
    fn add(&self, phase: usize, start: Instant) {
        self.observed.fetch_or(1 << phase, Ordering::Relaxed);
        self.times[phase].fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}
impl Drop for Variant {
    fn drop(&mut self) {
        let ns = self.times.each_ref().map(|v| v.load(Ordering::Relaxed));
        for (index, (phase, n)) in ["weight", "scorer", "collect", "changed_probe"]
            .into_iter()
            .zip(ns)
            .enumerate()
        {
            if self.observed.load(Ordering::Relaxed) & (1 << index) != 0 {
                COST.with_label_values(&[self.kind, phase])
                    .observe(n as f64 / 1e9);
            }
        }
        // Raw variant text is logged only when this diagnostic is explicitly enabled.
        tracing::debug!(target: "flapjack::query::variant_profile", variant_id=self.id, run_id=self.run_id, kind=self.kind, variant=%self.text, weight_ns=ns[0], scorer_ns=ns[1], collect_ns=ns[2], changed_probe_ns=ns[3], changed_clauses=self.changed.get_mut().unwrap().len(), probe_errors=self.probe_errors.load(Ordering::Relaxed), changed_segments=?self.segments.get_mut().unwrap(), "second-run variant profile");
    }
}
#[derive(Debug)]
pub(crate) struct Profiled {
    pub(crate) inner: Box<dyn Query>,
    pub(crate) profile: Arc<Variant>,
}
impl Clone for Profiled {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.box_clone(),
            profile: self.profile.clone(),
        }
    }
}
impl Query for Profiled {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let start = Instant::now();
        let weight = self.inner.weight(scoring);
        self.profile.add(0, start);
        let inner = weight?;
        let start = Instant::now();
        let clauses: Vec<_> = self
            .profile
            .changed
            .lock()
            .unwrap()
            .iter()
            .map(|(o, q)| (*o, q.box_clone()))
            .collect();
        let changed =
            (!clauses.is_empty()).then(|| Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>);
        self.profile.add(3, start);
        Ok(Box::new(ProfileWeight {
            inner,
            changed,
            profile: self.profile.clone(),
        }))
    }
    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}
// Bound hidden work in PhraseScorer::new as well as later live-doc advances.
// Doc frequencies bound all input postings; unknown shapes (e.g. fuzzy expansion)
// are refused before their weights/scorers can enumerate an unbounded dictionary.
const PROBE_ADVANCES: u32 = 1024;
fn probe_input_fits(
    query: &dyn Query,
    reader: &SegmentReader,
    remaining: &mut u32,
) -> tantivy::Result<bool> {
    use tantivy::query::{EmptyQuery, PhraseQuery, TermQuery};
    let Some(left) = remaining.checked_sub(1) else {
        return Ok(false);
    };
    *remaining = left;
    if let Some(boolean) = query.as_any().downcast_ref::<BooleanQuery>() {
        for (_, clause) in boolean.clauses() {
            if !probe_input_fits(clause.as_ref(), reader, remaining)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let terms = if let Some(term) = query.as_any().downcast_ref::<TermQuery>() {
        vec![term.term().clone()]
    } else if let Some(phrase) = query.as_any().downcast_ref::<PhraseQuery>() {
        phrase.phrase_terms()
    } else {
        return Ok(query.as_any().is::<EmptyQuery>());
    };
    for term in terms {
        let entries = reader
            .inverted_index(term.field())?
            .get_term_info(&term)?
            .map_or(0, |info| info.doc_freq);
        let Some(left) = remaining.checked_sub(entries.saturating_add(1)) else {
            return Ok(false);
        };
        *remaining = left;
    }
    Ok(true)
}
fn live_presence(probe: &mut dyn Scorer, reader: &SegmentReader, cap: u32) -> Option<bool> {
    let mut advances = 0;
    loop {
        if probe.doc() == TERMINATED {
            return Some(false);
        }
        if reader
            .alive_bitset()
            .is_none_or(|alive| alive.is_alive(probe.doc()))
        {
            return Some(true);
        }
        if advances == cap {
            return None;
        }
        probe.advance();
        advances += 1;
    }
}
fn bounded_probe(query: &dyn Query, reader: &SegmentReader) -> tantivy::Result<Option<bool>> {
    let mut remaining = PROBE_ADVANCES;
    if !probe_input_fits(query, reader, &mut remaining)? {
        return Ok(None);
    }
    let mut probe = query
        .weight(EnableScoring::disabled_from_schema(reader.schema()))?
        .scorer(reader, 1.0)?;
    Ok(live_presence(probe.as_mut(), reader, PROBE_ADVANCES))
}

struct ProfileWeight {
    inner: Box<dyn Weight>,
    changed: Option<Box<dyn Query>>,
    profile: Arc<Variant>,
}
impl Weight for ProfileWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let start = Instant::now();
        let scorer = self.inner.scorer(reader, boost);
        self.profile.add(1, start);
        let scorer = scorer?;
        // A separate, independently timed scorer: do not consume/reorder the real one.
        let start = Instant::now();
        let probe = self.changed.as_ref().and_then(|query| {
            bounded_probe(query.as_ref(), reader)
                .map_err(|_| {
                    self.profile.probe_errors.fetch_add(1, Ordering::Relaxed);
                })
                .ok()
                .flatten()
        });
        self.profile.add(3, start);
        // Unknown includes exhausted budgets, unsupported clauses and read errors.
        let presence = match probe {
            Some(true) => "present",
            Some(false) => "empty",
            None => "unknown",
        };
        self.profile
            .segments
            .lock()
            .unwrap()
            .insert(reader.segment_id().uuid_string(), presence);
        Ok(Box::new(ProfileScorer {
            inner: scorer,
            profile: self.profile.clone(),
        }))
    }
    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }
}
struct ProfileScorer {
    inner: Box<dyn Scorer>,
    profile: Arc<Variant>,
}
impl DocSet for ProfileScorer {
    fn advance(&mut self) -> DocId {
        let start = Instant::now();
        let doc = self.inner.advance();
        self.profile.add(2, start);
        doc
    }
    fn seek(&mut self, target: DocId) -> DocId {
        let start = Instant::now();
        let doc = self.inner.seek(target);
        self.profile.add(2, start);
        doc
    }
    fn doc(&self) -> DocId {
        self.inner.doc()
    }
    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }
}
impl Scorer for ProfileScorer {
    fn score(&mut self) -> Score {
        let start = Instant::now();
        let score = self.inner.score();
        self.profile.add(2, start);
        score
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::query::{PhraseQuery, TermQuery};
    use tantivy::schema::IndexRecordOption;
    use tantivy::{
        schema::{Schema, TEXT},
        Index,
    };
    #[test]
    fn review_phases_that_never_ran_do_not_publish_zero_samples() {
        let histogram = PLAN.with_label_values(&["budget_wait"]);
        let before = histogram.get_sample_count();
        drop(Planning::start());
        assert_eq!(
            histogram.get_sample_count(),
            before,
            "an absent phase is not a zero-duration observation"
        );
    }

    #[test]
    fn review_duration_buckets_resolve_microseconds_and_counts_are_integer() {
        PLAN.with_label_values(&["parse"]);
        COST.with_label_values(&["split", "scorer"]);
        for family in [PLAN.collect(), COST.collect()].into_iter().flatten() {
            for metric in family.get_metric() {
                let buckets = metric.get_histogram().get_bucket();
                assert!(
                    buckets[0].get_upper_bound() <= 0.000020,
                    "duration ladder must start near20us"
                );
                assert!(buckets.last().unwrap().get_upper_bound() >= 5.0);
            }
        }
        admitted([2, 0, 0]);
        let family = VARIANTS.collect();
        let buckets = family[0].get_metric()[0].get_histogram().get_bucket();
        assert_eq!(
            buckets[0].get_upper_bound(),
            0.0,
            "variant counts need a count ladder, not seconds"
        );
        assert!(buckets.iter().any(|b| b.get_upper_bound() == 2.0));
    }

    #[test]
    fn review_nonadjacent_phrase_probe_is_unknown_above_the_fixed_input_bound() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("text", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for _ in 0..4096 {
            writer
                .add_document(tantivy::doc!(field => "shoe filler rack"))
                .unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let phrase = PhraseQuery::new(
            ["shoe", "rack"]
                .map(|s| Term::from_field_text(field, s))
                .to_vec(),
        );
        let profile = Variant::new("split", "shoerack", 1);
        profile.changed(Occur::Must, &phrase);
        let actual = profile.wrap(Box::new(tantivy::query::EmptyQuery));
        assert_eq!(
            searcher
                .search(actual.as_ref(), &tantivy::collector::Count)
                .unwrap(),
            0
        );
        let presence = serde_json::to_value(&*profile.segments.lock().unwrap()).unwrap();
        assert_eq!(presence.as_object().unwrap().len(), 1);
        assert_eq!(
            presence.as_object().unwrap().values().next().unwrap(),
            "unknown",
            "probe must refuse the full hidden phrase scan, including scorer construction"
        );
    }

    #[test]
    fn review_unexecuted_variant_phases_have_no_zero_samples() {
        let histogram = COST.with_label_values(&["split", "collect"]);
        let before = histogram.get_sample_count();
        drop(Variant::new("split", "never-built", 1));
        assert_eq!(histogram.get_sample_count(), before);
    }

    #[test]
    fn review_deleted_record_advances_stop_at_the_cap_and_stay_unknown() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("text", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for _ in 0..4 {
            writer
                .add_document(tantivy::doc!(field => "deleted"))
                .unwrap();
        }
        writer.add_document(tantivy::doc!(field => "keep")).unwrap();
        writer.commit().unwrap();
        writer.delete_term(Term::from_field_text(field, "deleted"));
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let reader = searcher.segment_reader(0);
        let query = TermQuery::new(
            Term::from_field_text(field, "deleted"),
            IndexRecordOption::Basic,
        );
        let mut scorer = query
            .weight(EnableScoring::disabled_from_searcher(&searcher))
            .unwrap()
            .scorer(reader, 1.0)
            .unwrap();
        assert_eq!(live_presence(scorer.as_mut(), reader, 2), None);
        assert_eq!(scorer.doc(), 2, "exactly two advances, no scan to the end");
        assert_eq!(bounded_probe(&query, reader).unwrap(), Some(false));
        let fuzzy = crate::query::typo_terms::CachedFuzzyTermQuery::new_prefix(
            Term::from_field_text(field, "ke"),
            0,
            true,
        );
        assert_eq!(
            bounded_probe(&fuzzy, reader).unwrap(),
            None,
            "unsupported dictionary expansion is not run"
        );
    }

    #[test]
    fn planning_holder_precedes_executor_and_restores_nested_holder() {
        let outer = Planning::start();
        {
            let _timer = PlanTimer::start("fan_out_wait");
        }
        let inner = Planning::start();
        {
            let _timer = PlanTimer::start("dictionary_plan");
        }
        assert!(inner.parts.borrow().contains_key("dictionary_plan"));
        assert!(!outer.parts.borrow().contains_key("dictionary_plan"));
        drop(inner);
        {
            let _timer = PlanTimer::start("parse");
        }
        assert_eq!(
            outer.parts.borrow().keys().copied().collect::<Vec<_>>(),
            vec!["fan_out_wait", "parse"]
        );
    }
    #[test]
    fn executor_typo_walks_are_not_charged_to_the_pre_executor_holder() {
        let holder = Planning::start();
        {
            let _executor_walk = PlanTimer::start("typo_walk");
        }
        assert!(!holder.parts.borrow().contains_key("typo_walk"));
        {
            let _plan = PlanTimer::start("dictionary_plan");
            let _walk = PlanTimer::start("typo_walk");
        }
        assert!(holder.parts.borrow().contains_key("typo_walk"));
    }
    #[test]
    fn diagnostic_read_errors_do_not_fail_the_real_query() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("text", TEXT);
        let unindexed = schema.add_text_field("unindexed", tantivy::schema::STORED);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(field => "retained"))
            .unwrap();
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let profile = Variant::new("split", "diagnostic-error", 1);
        profile.changed(
            Occur::Must,
            &TermQuery::new(
                Term::from_field_text(unindexed, "missing"),
                IndexRecordOption::Basic,
            ),
        );
        let actual = profile.wrap(Box::new(tantivy::query::AllQuery));
        assert_eq!(
            searcher
                .search(actual.as_ref(), &tantivy::collector::Count)
                .unwrap(),
            1
        );
        assert!(profile.probe_errors.load(Ordering::Relaxed) > 0);
        assert_eq!(
            profile
                .segments
                .lock()
                .unwrap()
                .values()
                .copied()
                .collect::<Vec<_>>(),
            vec!["unknown"]
        );
        let unknown = Variant::new("pair_join", "unsupported-clause", 1);
        assert_eq!(
            searcher
                .search(
                    unknown.wrap(Box::new(tantivy::query::AllQuery)).as_ref(),
                    &tantivy::collector::Count
                )
                .unwrap(),
            1
        );
        assert!(
            unknown
                .segments
                .lock()
                .unwrap()
                .values()
                .all(|v| *v == "unknown"),
            "an unidentified changed clause must not be reported empty"
        );
    }
    #[test]
    fn variant_probe_is_live_exact_and_does_not_consume_the_actual_scorer() {
        let mut schema = Schema::builder();
        let field = schema.add_text_field("text", TEXT);
        let schema = schema.build();
        let index = Index::create_in_ram(schema);
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for text in ["red shoe rack", "red shoe filler rack", "deleted shoe rack"] {
            writer.add_document(tantivy::doc!(field => text)).unwrap();
            writer
                .add_document(tantivy::doc!(field => "keep segment"))
                .unwrap();
            writer.commit().unwrap();
        }
        writer.delete_term(Term::from_field_text(field, "deleted"));
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let phrase: Box<dyn Query> = Box::new(PhraseQuery::new(
            ["shoe", "rack"]
                .map(|s| Term::from_field_text(field, s))
                .to_vec(),
        ));
        let full: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(field, "red"),
                    IndexRecordOption::WithFreqs,
                )),
            ),
            (Occur::Must, phrase.box_clone()),
        ]));
        let profile = Variant::new("split", "red shoerack", 1);
        profile.changed(Occur::Must, phrase.as_ref());
        let measured = profile.wrap(full.box_clone());
        let plain = searcher
            .search(
                full.as_ref(),
                &(
                    tantivy::collector::Count,
                    tantivy::collector::TopDocs::with_limit(10).order_by_score(),
                ),
            )
            .unwrap();
        let actual = searcher
            .search(
                measured.as_ref(),
                &(
                    tantivy::collector::Count,
                    tantivy::collector::TopDocs::with_limit(10).order_by_score(),
                ),
            )
            .unwrap();
        assert_eq!(plain, actual);
        assert_eq!(actual.0, 1);
        let present = profile
            .segments
            .lock()
            .unwrap()
            .values()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(present.len(), 3);
        assert_eq!(present.iter().filter(|v| **v == "present").count(), 1);
        assert!(profile.times.iter().all(|t| t.load(Ordering::Relaxed) > 0));
    }
}
