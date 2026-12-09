//! Exact, segment-local rejection of a split with an empty required clause.
//! This never uses the diagnostic probe's cap or changes a surviving scorer.
use once_cell::sync::Lazy;
use prometheus::{core::Collector, proto::MetricFamily, IntCounterVec, Opts};
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    Required,
    OptionalWords,
    AdvancedSyntax,
    NonRequired,
    Disabled,
    Join,
    Empty,
    Present,
}
impl Reason {
    fn labels(self) -> [&'static str; 2] {
        match self {
            Self::Required => ["admission", "required_changed_clause"],
            Self::OptionalWords => ["admission", "optional_words"],
            Self::AdvancedSyntax => ["admission", "advanced_syntax"],
            Self::NonRequired => ["admission", "non_required_clause"],
            Self::Disabled => ["admission", "forced_off"],
            Self::Join => ["admission", "join_unchanged"],
            Self::Empty => ["segment", "changed_empty"],
            Self::Present => ["segment", "changed_present"],
        }
    }
}
static DECISIONS: Lazy<IntCounterVec> = Lazy::new(|| {
    IntCounterVec::new(Opts::new(
    "flapjack_search_second_run_gate_total", "Split-pair admissions/fallback reasons and exact segment decisions; distinct from whole-request second-run counts"), &["stage","reason"]).unwrap()
});
#[cfg(test)]
thread_local! { static CAPTURE: std::cell::RefCell<Option<Vec<Reason>>> = const { std::cell::RefCell::new(None) }; }
pub(crate) fn observe(reason: Reason) {
    DECISIONS.with_label_values(&reason.labels()).inc();
    #[cfg(test)]
    CAPTURE.with(|v| {
        if let Some(events) = v.borrow_mut().as_mut() {
            events.push(reason);
        }
    });
}
pub(crate) fn gather() -> Vec<MetricFamily> {
    DECISIONS.collect()
}
#[cfg(test)]
pub(crate) fn capture<T>(run: impl FnOnce() -> T) -> (T, Vec<Reason>) {
    CAPTURE.with(|v| assert!(v.replace(Some(Vec::new())).is_none()));
    let result = run();
    let events = CAPTURE.with(|v| v.replace(None).unwrap());
    (result, events)
}

pub(crate) fn wrap(
    full: Box<dyn Query>,
    changed: Box<dyn Query>,
    occur: Occur,
    fallback: Option<Reason>,
) -> Box<dyn Query> {
    if let Some(reason) = fallback.or_else(|| (occur != Occur::Must).then_some(Reason::NonRequired))
    {
        observe(reason);
        return full;
    }
    observe(Reason::Required);
    Box::new(Guarded { full, changed })
}
#[derive(Debug)]
pub(crate) struct Guarded {
    pub(crate) full: Box<dyn Query>,
    changed: Box<dyn Query>,
}
impl Guarded {
    pub(crate) fn with_full(&self, full: Box<dyn Query>) -> Box<dyn Query> {
        Box::new(Self {
            full,
            changed: self.changed.box_clone(),
        })
    }
}
impl Clone for Guarded {
    fn clone(&self) -> Self {
        Self {
            full: self.full.box_clone(),
            changed: self.changed.box_clone(),
        }
    }
}
impl Query for Guarded {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(GateWeight {
            changed: self
                .changed
                .weight(EnableScoring::disabled_from_schema(scoring.schema()))?,
            full: self.full.weight(scoring)?,
        }))
    }
    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.full.query_terms(visitor);
    }
}
struct GateWeight {
    changed: Box<dyn Weight>,
    full: Box<dyn Weight>,
}
impl GateWeight {
    fn present(&self, reader: &SegmentReader) -> tantivy::Result<bool> {
        let mut changed = self.changed.scorer(reader, 1.0)?;
        while changed.doc() != TERMINATED
            && reader
                .alive_bitset()
                .is_some_and(|a| !a.is_alive(changed.doc()))
        {
            changed.advance();
        }
        let present = changed.doc() != TERMINATED;
        observe(if present {
            Reason::Present
        } else {
            Reason::Empty
        });
        Ok(present)
    }
}
impl Weight for GateWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        if self.present(reader)? {
            self.full.scorer(reader, boost)
        } else {
            Ok(Box::new(EmptyScorer))
        }
    }
    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.full.explain(reader, doc)
    }
    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        if self.present(reader)? {
            self.full.count(reader)
        } else {
            Ok(0)
        }
    }
    fn for_each(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        if self.present(reader)? {
            self.full.for_each(reader, callback)
        } else {
            Ok(())
        }
    }
    fn for_each_no_score(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        if self.present(reader)? {
            self.full.for_each_no_score(reader, callback)
        } else {
            Ok(())
        }
    }
    fn for_each_pruning(
        &self,
        threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        if self.present(reader)? {
            self.full.for_each_pruning(threshold, reader, callback)
        } else {
            Ok(())
        }
    }
}
