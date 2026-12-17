//! Count, then rank (piece P1, first slice, of the stop-early design:
//! handoffs `2026-12-06_search_stop_early_design.md` §1, A and B.1).
//!
//! A proven fit counts once in forward order, unchanged. Otherwise A counts
//! evenly spread levels with fresh forward cursors per level, stopping only
//! after actual work at a complete level. Each segment retains its own covered
//! fraction, match bits and top bucket. A small stopped count keeps the exact
//! path; a large one estimates nbHits and walks the whole static order, testing
//! unknown records directly. Complete counts still use the existing rank/walk.
pub(super) mod membership;

use super::fast::{GlobalRankKey, TextFloor};
use super::tagged_route::Routed;
use super::tagged_word::{merge, TagState, TaggedWordQuery};
use crate::error::Result;
use crate::query::executor::CollectorFallback;
use crate::types::TagExecution;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tantivy::postings::{BlockSegmentPostings, Postings, SegmentPostings, TermInfo};
use tantivy::query::{BitSetDocSet, BooleanQuery, EnableScoring, Occur, Query, Scorer, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{
    DocAddress, DocId, DocSet, InvertedIndexReader, Searcher, SegmentReader, TERMINATED,
};
use tantivy_common::BitSet;

/// Phase A stops after the round in which it reaches this many matches...
pub(crate) const MATCH_CAP: u64 = 100_000;
/// ...or this many decoded entries.
pub(crate) const ENTRY_CAP: u64 = 8_000_000;
/// Work units for ranking every match (#409's W).
pub(crate) const WORK: u64 = 20_000_000;
/// The most a walk spends, and the gate: the tags' path answers when its
/// estimate is no more. A budget stop should cost about 20 ms alone. At
/// W = 20M, budget stops took 47 to 48 ms on the hosted 8-core runner
/// (2.4 ns a unit) and 39.9 / 48.2 ms on the laptop at 600k (2.2 ns a
/// unit): 20 ms / 2.2 ns = 9.1M.
pub(crate) const WALK_WORK: u64 = 9_000_000;
/// A match's cost: one block read per list seek, one position record per
/// position list, and the key with its static values.
pub(super) const SEEK_UNITS: u64 = 130;
const POSITION_UNITS: u64 = 21;
const MATCH_UNITS: u64 = 400;
/// The tags' path for the same search, in thousandths of a unit: each
/// entry of every planned list its tag build decodes, and each unit of a
/// match's key (position lists x 21 + 400). Entries: 0.52 ns each on the
/// 600k catalog (`count_then_rank_rows`) over the walk's 2.2 ns a unit.
/// Keys: the hosted whole-call times of the tags' path over their key
/// units, in the walk's 2.4 ns there: `ivory desk light` 35.6 ms at 3M
/// (21M key units) and 67.7 ms at 5M (35M), `amber` 9.9 ms at 3M (about
/// 15k matches, 6M) and 20.5 ms at 5M (25,138 matches, 10M): 0.68 to 0.83.
/// The laptop's tags-only parts give 0.2 to 0.65; the hosted whole call
/// is what a customer waits for.
const TAG_ENTRY_MILLIUNITS: u64 = 235;
const TAG_KEY_MILLIUNITS: u64 = 750;
const CHUNKS: u32 = 64;
/// At least this many spread chunks per segment, or the whole short segment.
const MIN_SAMPLE_CHUNKS: u32 = 4;
/// Tantivy's union window: no chunk is smaller.
const MIN_CHUNK: u32 = 4_096;
/// A word tests a chunk's candidates by seeking its lists while candidates
/// x lists x this stay under its entries in the chunk; else it decodes them.
/// Unmeasured: it moves time, never the answer.
const SEEK_OVER_DECODE: u64 = 8;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub work: u64,
    pub matches: u64,
    pub entries: u64,
    /// Records in a chunk at least (tests lower it to reach many chunks).
    pub chunk: u32,
}

impl Limits {
    pub(crate) const DESIGN: Limits = Limits {
        work: WORK,
        matches: MATCH_CAP,
        entries: ENTRY_CAP,
        chunk: MIN_CHUNK,
    };

    fn current() -> Limits {
        #[cfg(test)]
        if let Some(limits) = LIMITS.with(std::cell::Cell::get) {
            return limits;
        }
        Limits::DESIGN
    }
}

/// Each routed execution's own page (ids) and nbHits, in execution order.
#[cfg(test)]
pub(crate) type Pages = Vec<(Vec<String>, usize)>;

#[cfg(test)]
thread_local! {
    /// Replaces the design's limits for searches on this thread.
    pub(crate) static LIMITS: std::cell::Cell<Option<Limits>> = const { std::cell::Cell::new(None) };
    /// Sends every search on this thread to the tags, as before this route.
    pub(crate) static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// When set, each routed execution on this thread leaves its page (ids)
    /// and nbHits here, as ranked, before any second run replaces them.
    pub(crate) static PAGES: std::cell::RefCell<Option<Pages>> =
        const { std::cell::RefCell::new(None) };
    /// Chunks whose candidates a filter gave (it drove the count).
    pub(crate) static FILTER_DROVE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Searches on this thread whose count finished over the work walk,
    /// whatever the tags' path would cost: tests of the walk itself.
    pub(crate) static WALK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static NATIVE_REUSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Counts on this thread mark no T.
    pub(crate) static NO_TOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Sample-walk work, numeric column reads, and full keys ranked (test seam).
    pub(crate) static SAMPLE_WORK: std::cell::Cell<[u64; 3]> = const { std::cell::Cell::new([0; 3]) };
    /// The last count's tags' path parts: entries, key units.
    pub(crate) static TAG_PARTS: std::cell::Cell<[u64; 2]> = const { std::cell::Cell::new([0; 2]) };
}

/// One execution's count and ranking work, for its report.
#[derive(Default)]
pub(crate) struct CountStats {
    counted: AtomicU64,
    ranked_all: AtomicU64,
    entries: AtomicU64,
    opens: AtomicU64,
    seek_tests: AtomicU64,
    seeks: AtomicU64,
    /// How the walk stopped (`walk::Stop` as its index, plus one), the
    /// static-order records it walked and its rounds.
    pub(super) walk_stop: AtomicU64,
    pub(super) walked: AtomicU64,
    pub(super) rounds: AtomicU64,
    /// Zero for an exact count; sampled counts are always at least one.
    estimate: AtomicU64,
}

impl CountStats {
    pub(crate) fn estimated_total(&self) -> Option<usize> {
        let total = self.estimate.load(Ordering::Relaxed);
        (total > 0).then_some(total as usize)
    }
    /// An exact count does not prove a page returned after the walk's cutoff.
    pub(crate) fn exhaustive(&self) -> bool {
        self.estimated_total().is_none()
            && (self.walk_stop.load(Ordering::Relaxed) != super::walk::Stop::Budget as u64 + 1
                || self.ranked_all.load(Ordering::Relaxed) != 0)
    }

    pub(crate) fn exact_page(&self) {
        self.ranked_all.store(1, Ordering::Relaxed);
    }

    pub(crate) fn report(&self, words: TagExecution) -> TagExecution {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        TagExecution {
            counted: load(&self.counted),
            ranked_all: load(&self.ranked_all),
            count_entries: load(&self.entries),
            count_opens: load(&self.opens),
            count_seek_tests: load(&self.seek_tests),
            probe_seeks: load(&self.seeks),
            stop_top: u64::from(load(&self.walk_stop) == 1),
            stop_proved: u64::from(load(&self.walk_stop) == 2),
            stop_budget: u64::from(load(&self.walk_stop) == 3),
            walked: load(&self.walked),
            walk_rounds: load(&self.rounds),
            ..words
        }
    }
}

type RankedPage = Vec<(GlobalRankKey, DocAddress)>;
type Ranked = (usize, RankedPage);

impl Routed {
    /// Count, then rank every match when that is cheap: the match count and
    /// the best `window` matches, exactly as the tags rank them. When they
    /// do not fit the work, the top bucket, then the walk (`walk`). `None`
    /// keeps the tags' path: the query is not the words and filters alone,
    /// too few sampled matches are held, a filter is unsupported, or the
    /// key has a part the walk cannot bound.
    pub(crate) fn count_then_rank(
        &self,
        searcher: &Searcher,
        query: &dyn Query,
        window: usize,
    ) -> Result<Option<Ranked>> {
        #[cfg(test)]
        if OFF.with(std::cell::Cell::get) {
            return Ok(None);
        }
        let Some(filters) = filters(query) else {
            CollectorFallback::UnsupportedQuery.record();
            return Ok(None);
        };
        let limits = Limits::current();
        let filter_queries = filters;
        let filters = filter_queries
            .iter()
            .map(|filter| filter.weight(EnableScoring::disabled_from_searcher(searcher)))
            .collect::<tantivy::Result<Vec<_>>>()?;
        self.count.counted.store(1, Ordering::Relaxed);
        #[cfg(test)]
        let started = std::time::Instant::now();
        let counted = count(&self.states, searcher, &filters, limits)?;
        #[cfg(test)]
        super::tagged_route::note_time("count", started);
        #[cfg(test)]
        TAG_PARTS.with(|parts| parts.set(counted.tag_parts));
        self.count.entries.store(counted.entries, Ordering::Relaxed);
        self.count.opens.store(counted.opens, Ordering::Relaxed);
        let seek_tests = &self.count.seek_tests;
        seek_tests.store(counted.seek_tests, Ordering::Relaxed);
        if !counted.finished {
            let records: usize = counted.matches.iter().map(|m| m.len()).sum();
            let fallback = if counted.coverage.is_none() {
                Some(CollectorFallback::MissingCoverage)
            } else if !self.estimates {
                Some(CollectorFallback::EstimatesDisabled)
            } else if !self.computer.walks() {
                Some(CollectorFallback::UnsupportedWalk)
            } else if records
                < self
                    .computer
                    .plan()
                    .pagination_limit
                    .max(super::LOW_HIT_WINDOW)
            {
                Some(CollectorFallback::InsufficientSample)
            } else {
                None
            };
            if let Some(reason) = fallback {
                reason.record();
                return Ok(None);
            }
            // Prepare only supported membership, on this pinned reader. An
            // unsupported filter keeps the exact path for every page.
            let members = searcher
                .segment_readers()
                .iter()
                .map(|reader| {
                    membership::Membership::open(
                        &self.states,
                        reader,
                        &filter_queries,
                        self.filter.as_ref(),
                    )
                })
                .collect::<tantivy::Result<Option<Vec<_>>>>()?;
            let Some(members) = members else {
                CollectorFallback::UnsupportedMembership.record();
                return Ok(None);
            };
            let estimate = counted.estimated_total();
            self.count
                .estimate
                .store(estimate as u64, Ordering::Relaxed);
            crate::query::executor::observe_search_sample();
            if window == 0 {
                return Ok(Some((estimate, Vec::new())));
            }
            let budget = limits.work.min(WALK_WORK);
            let walked = self.sample_then_walk(searcher, window, counted, members, budget)?;
            // A cold static order still uses today's collector once, but its
            // response keeps this query's estimate and flags (including hpp0).
            return Ok(walked.map(|ranked| (estimate, ranked)));
        }
        let records = counted.matches.iter().map(|m| m.len()).sum();
        if window == 0 {
            return Ok(Some((records, Vec::new())));
        }
        if counted.work > limits.work {
            // The walk can spend all of its budget: when the tags' path
            // costs no more, it answers, exactly.
            let budget = limits.work.min(WALK_WORK);
            #[cfg(test)]
            let forced = WALK.with(std::cell::Cell::get);
            #[cfg(not(test))]
            let forced = false;
            if counted.tags <= budget && !forced {
                CollectorFallback::NativeTagsCheaper.record();
                #[cfg(test)]
                NATIVE_REUSES.with(|v| v.set(v.get() + 1));
                // Reuse M rather than executing filter/deletion scorers again.
                let ranked =
                    self.computer
                        .rank_counted(searcher, window, counted.matches, |_| Ok(None))?;
                return Ok(Some((records, ranked)));
            }
            #[cfg(test)]
            let started = std::time::Instant::now();
            let walked = self.top_then_walk(searcher, window, counted, budget)?;
            #[cfg(test)]
            super::tagged_route::note_time("walk", started);
            return Ok(walked.map(|ranked| (records, ranked)));
        }
        let matches = counted.matches;
        #[cfg(test)]
        let started = std::time::Instant::now();
        let ranked = self
            .computer
            .rank_counted(searcher, window, matches, |reader| {
                Probe::open(
                    &self.states,
                    reader,
                    Arc::clone(&self.count),
                    self.computer.tag_proximity(),
                )
                .map(Some)
            })?;
        #[cfg(test)]
        super::tagged_route::note_time("rank", started);
        self.count.ranked_all.store(1, Ordering::Relaxed);
        Ok(Some((records, ranked)))
    }

    pub(crate) fn facet_floors(&self, searcher: &Searcher) -> Result<Option<Vec<TextFloor>>> {
        if self.states.len() != 1 || !self.computer.walks() {
            return Ok(None);
        }
        Ok(Some(
            searcher
                .segment_readers()
                .iter()
                .map(|r| self.floor(r))
                .collect::<tantivy::Result<_>>()?,
        ))
    }

    pub(crate) fn facet_window(
        &self,
        searcher: &Searcher,
        window: usize,
        matches: Vec<BitSet>,
        floors: Vec<TextFloor>,
    ) -> Result<(Option<RankedPage>, Vec<BitSet>)> {
        let mut candidates = matches.clone();
        let mut floors = floors;
        let mut work = membership::Budget {
            limit: Limits::current().work.min(WALK_WORK),
            ..Default::default()
        };
        self.facet_tiers(searcher, window, &mut candidates, &mut floors, &mut work)?;
        let counted = Counted {
            tag_keys: true,
            floors: Some(floors),
            // Preserve the exact facet pass's membership if the walk declines
            // or spends its allowance. One bitmap copy; never execute the query twice.
            matches: candidates,
            tops: searcher
                .segment_readers()
                .iter()
                .map(|r| BitSet::with_max_value(r.max_doc().max(1)))
                .collect(),
            costs: vec![(MATCH_UNITS, 0); searcher.segment_readers().len()],
            finished: true,
            ..Default::default()
        };
        let ranked = self.top_then_walk(searcher, window, counted, work.limit - work.spent)?;
        let page = ranked.filter(|_| {
            self.count.walk_stop.load(Ordering::Relaxed) != super::walk::Stop::Budget as u64 + 1
        });
        Ok((page, matches))
    }

    /// With text before static order, a segment's whole window of best-text
    /// matches excludes every worse tier from the page, including offsets.
    /// Counts keep the original membership; scratch and scalar work are bounded.
    fn facet_tiers(
        &self,
        searcher: &Searcher,
        window: usize,
        matches: &mut [BitSet],
        floors: &mut [TextFloor],
        work: &mut membership::Budget,
    ) -> tantivy::Result<()> {
        use super::fast::{key_parts, Part, KEY_WIDTH};
        if self.states.len() != 1 {
            return Ok(());
        }
        let plan = self.computer.plan();
        let (_, parts) = key_parts(plan);
        let at = parts
            .iter()
            .position(Part::is_static)
            .unwrap_or(parts.len());
        if !parts[at..].iter().all(Part::is_static) {
            return Ok(());
        }
        for ((reader, members), floor) in searcher.segment_readers().iter().zip(matches).zip(floors)
        {
            if members.len() == 0 {
                continue;
            }
            let words = u64::from(reader.max_doc()).div_ceil(64);
            let units = members.len() as u64 * (parts.len() as u64 + 1) + words * 4;
            let bytes = members.len() * std::mem::size_of::<DocId>() + words as usize * 8;
            let Some(_scratch) = crate::MemoryObserver::global().reserve_cache(bytes) else {
                continue;
            };
            if !work.charge(units) {
                continue;
            }
            let tags = self.states[0].segment(reader)?;
            let mut docs = BitSetDocSet::from(members.clone());
            let mut best = [u32::MAX; KEY_WIDTH];
            let mut kept = Vec::with_capacity(members.len());
            while docs.doc() != TERMINATED {
                let text = super::tagged_word::text_from_tag(plan, tags.get(docs.doc()));
                let mut key = [0; KEY_WIDTH];
                for (i, part) in parts.iter().enumerate() {
                    key[i] = match part {
                        Part::Typo => u32::from(text.typo),
                        Part::Attribute => text.attribute,
                        Part::Exact => u32::from(text.exact),
                        _ => 0,
                    };
                }
                if key < best {
                    best = key;
                    kept.clear();
                    *floor = TextFloor {
                        typo: u32::from(text.typo),
                        proximity: 0,
                        attribute: text.attribute,
                        exact: u32::from(text.exact),
                    };
                }
                if key == best {
                    kept.push(docs.doc());
                }
                docs.advance();
            }
            if kept.len() >= window {
                *members = BitSet::with_max_value(reader.max_doc().max(1));
                for doc in kept {
                    members.insert(doc);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn note_page(&self, documents: &[crate::types::ScoredDocument], total: usize) {
        PAGES.with(|pages| {
            if let Some(pages) = pages.borrow_mut().as_mut() {
                let ids = documents.iter().map(|d| d.document.id.clone()).collect();
                pages.push((ids, total));
            }
        });
    }
}

/// The filters beside the routed words, when the query is the words alone
/// or the words and filters under one `Must` (`apply_filter`).
fn filters(query: &dyn Query) -> Option<Vec<&dyn Query>> {
    if is_words(query) {
        return Some(Vec::new());
    }
    let boolean = query.downcast_ref::<BooleanQuery>()?;
    let mut words = 0;
    let mut filters = Vec::new();
    for (occur, clause) in boolean.clauses() {
        if *occur != Occur::Must {
            return None;
        }
        if is_words(clause.as_ref()) {
            words += 1;
        } else {
            filters.push(clause.as_ref());
        }
    }
    (words == 1).then_some(filters)
}

/// `Routed::query`: one word's query, or every word's under `Must`.
fn is_words(query: &dyn Query) -> bool {
    query.is::<TaggedWordQuery>()
        || query.downcast_ref::<BooleanQuery>().is_some_and(|boolean| {
            !boolean.clauses().is_empty()
                && boolean
                    .clauses()
                    .iter()
                    .all(|(occur, clause)| *occur == Occur::Must && clause.is::<TaggedWordQuery>())
        })
}

/// One list's cursor over a segment, opened on first use and asked at
/// rising targets only: never reopened.
struct ListCursor {
    index: Arc<InvertedIndexReader>,
    info: TermInfo,
    block: Option<BlockSegmentPostings>,
    /// The highest target asked: every doc of the list below it that the
    /// current block does not hold lies before that block.
    asked: DocId,
    /// First doc of the block last counted as decoded.
    counted: DocId,
    /// Times opened (at most once), and membership tests, for the report.
    opens: u64,
    seeks: u64,
}

impl ListCursor {
    fn new(index: Arc<InvertedIndexReader>, info: TermInfo) -> Self {
        ListCursor {
            index,
            info,
            block: None,
            asked: 0,
            counted: TERMINATED,
            opens: 0,
            seeks: 0,
        }
    }

    fn at(&mut self, target: DocId) -> tantivy::Result<&mut BlockSegmentPostings> {
        debug_assert!(target >= self.asked, "count cursors only move forward");
        if self.block.is_none() {
            self.block = Some(
                self.index
                    .read_block_postings_from_terminfo(&self.info, IndexRecordOption::Basic)?,
            );
            self.opens += 1;
        }
        self.asked = target;
        Ok(self.block.as_mut().expect("opened above"))
    }

    /// Adds the loaded block's entries to `entries` once.
    fn count_block(&mut self, entries: &mut u64) {
        let docs = self.block.as_ref().map_or(&[][..], |block| block.docs());
        if let Some(&first) = docs.first() {
            if first != self.counted {
                self.counted = first;
                *entries += docs.len() as u64;
            }
        }
    }

    /// Calls `each` for every doc of the list in `lo..hi`.
    fn range(
        &mut self,
        (lo, hi): (DocId, DocId),
        entries: &mut u64,
        mut each: impl FnMut(DocId),
    ) -> tantivy::Result<()> {
        let mut at = self.at(lo)?.seek(lo);
        loop {
            self.count_block(entries);
            let block = self.block.as_mut().expect("opened by at");
            let docs = block.docs();
            if docs.is_empty() {
                break;
            }
            let mut past = false;
            for &doc in &docs[at.min(docs.len())..] {
                if doc >= hi {
                    past = true;
                    break;
                }
                each(doc);
            }
            if past {
                break;
            }
            block.advance();
            at = 0;
        }
        // Every doc below `hi` was read: the next target may start there.
        self.asked = self.asked.max(hi);
        Ok(())
    }

    fn contains(&mut self, doc: DocId, entries: &mut u64) -> tantivy::Result<bool> {
        self.seeks += 1;
        let at = self.at(doc)?.seek(doc);
        self.count_block(entries);
        let docs = self.block.as_ref().expect("opened by at").docs();
        Ok(docs.get(at) == Some(&doc))
    }
}

/// One filter's scorer over a segment, built once and asked at rising
/// targets only: never rebuilt (a rebuilt range rescans its column).
struct FilterCursor {
    scorer: Box<dyn Scorer>,
    asked: DocId,
    /// The filter's size hint in this segment, to order the clauses.
    size: u64,
}

impl FilterCursor {
    fn at(&mut self, target: DocId) -> &mut dyn Scorer {
        debug_assert!(target >= self.asked, "count scorers only move forward");
        self.asked = target;
        if self.scorer.doc() < target {
            self.scorer.seek(target);
        }
        self.scorer.as_mut()
    }
}

#[derive(Clone, Copy)]
enum Clause {
    Word(usize),
    Filter(usize),
}

/// One segment's count: its clauses, smallest first, and its matches.
struct SegmentCount<'a> {
    reader: &'a SegmentReader,
    /// Per word, its matching lists here and their entries.
    words: Vec<(Vec<ListCursor>, u64)>,
    /// T marking: per word, its zero-typo lists (exact word or prefix) on
    /// the first path where every word has one, and their entries; empty
    /// when no path has one for every word. A match is in T when each word
    /// is in one of its lists there.
    top: Vec<(Vec<ListCursor>, u64)>,
    tops: BitSet,
    filters: Vec<FilterCursor>,
    order: Vec<Clause>,
    chunk: u32,
    chunks: u32,
    matches: BitSet,
    /// The design's c_m here: K list seeks, the position lists, the key.
    cost: u64,
    /// The tag build's entries here: every planned list's, label lists too.
    tag_entries: u64,
    /// The tags' key per match: the position lists, the key.
    key_cost: u64,
    /// K: the lists the probe opens here, once, if the segment has a match.
    probe_lists: u64,
    /// Lists a ranker opens here: the probe's K and the position lists.
    opens: u64,
    scratch: Vec<u64>,
    seen: u64,
    covered: u32,
}

impl<'a> SegmentCount<'a> {
    fn open(
        states: &[Arc<TagState>],
        reader: &'a SegmentReader,
        filters: &[Box<dyn Weight>],
        min_chunk: u32,
    ) -> tantivy::Result<Self> {
        let max_doc = reader.max_doc();
        let (mut lists, mut positions) = (filters.len() as u64, 0u64);
        let mut tag_entries = 0u64;
        let mut words = Vec::with_capacity(states.len());
        // Per word, its zero-typo matching lists with their path code (byte
        // 0 of the tag bits: 255 minus the path index, `tagged_word`).
        let mut zero_typo = Vec::with_capacity(states.len());
        for state in states {
            let planned = state.planned_lists(reader).ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("count: word plan already consumed".into())
            })?;
            let search = reader.inverted_index(state.spec.search_field)?;
            let exact = reader.inverted_index(state.spec.exact_field)?;
            lists += planned.len() as u64;
            tag_entries += planned
                .iter()
                .map(|(_, info, _, _)| u64::from(info.doc_freq))
                .sum::<u64>();
            positions += state.positions(reader)?.len() as u64;
            let index = |on_search: bool| if on_search { &search } else { &exact };
            zero_typo.push(
                planned
                    .iter()
                    .filter(|(_, _, bits, label_only)| !label_only && bits & 0xFF != 0)
                    .map(|(on_search, info, bits, _)| {
                        let list = ListCursor::new(Arc::clone(index(*on_search)), info.clone());
                        (bits & 0xFF, list)
                    })
                    .collect::<Vec<_>>(),
            );
            let mut entries = 0u64;
            let cursors = planned
                .into_iter()
                .filter(|(_, _, _, label_only)| !label_only)
                .map(|(on_search, info, _, _)| {
                    entries += u64::from(info.doc_freq);
                    ListCursor::new(Arc::clone(index(on_search)), info)
                })
                .collect();
            words.push((cursors, entries));
        }
        let probe_lists = lists - filters.len() as u64;
        // The first path (highest code) holding a zero-typo list of every word.
        let first = zero_typo
            .iter()
            .map(|lists| lists.iter().map(|(code, _)| *code).collect::<Vec<_>>())
            .reduce(|a, b| a.into_iter().filter(|code| b.contains(code)).collect())
            .and_then(|codes| codes.into_iter().max());
        let top = match first {
            Some(first) => zero_typo
                .into_iter()
                .map(|lists| {
                    let lists: Vec<ListCursor> = lists
                        .into_iter()
                        .filter(|(code, _)| *code == first)
                        .map(|(_, list)| list)
                        .collect();
                    let entries = lists.iter().map(|l| u64::from(l.info.doc_freq)).sum();
                    (lists, entries)
                })
                .collect(),
            None => Vec::new(),
        };
        let mut filters: Vec<FilterCursor> = filters
            .iter()
            .map(|weight| {
                let scorer = weight.scorer(reader, 1.0)?;
                Ok(FilterCursor {
                    size: u64::from(scorer.size_hint()),
                    scorer,
                    asked: 0,
                })
            })
            .collect::<tantivy::Result<_>>()?;
        let mut order: Vec<(u64, Clause)> = words
            .iter()
            .enumerate()
            .map(|(i, (_, entries))| (*entries, Clause::Word(i)))
            .chain(
                filters
                    .iter_mut()
                    .enumerate()
                    .map(|(i, filter)| (filter.size, Clause::Filter(i))),
            )
            .collect();
        order.sort_by_key(|(size, _)| *size);
        if states.len() < 2 {
            positions = 0;
        }
        let chunk = max_doc.div_ceil(CHUNKS).max(min_chunk);
        Ok(SegmentCount {
            reader,
            words,
            top,
            tops: BitSet::with_max_value(max_doc.max(1)),
            filters,
            order: order.into_iter().map(|(_, clause)| clause).collect(),
            chunk,
            chunks: max_doc.div_ceil(chunk),
            matches: BitSet::with_max_value(max_doc.max(1)),
            cost: lists * SEEK_UNITS + positions * POSITION_UNITS + MATCH_UNITS,
            tag_entries,
            key_cost: positions * POSITION_UNITS + MATCH_UNITS,
            probe_lists,
            opens: probe_lists + positions,
            scratch: Vec::new(),
            seen: 0,
            covered: 0,
        })
    }

    fn meters(&self) -> (u64, u64) {
        let opens = self
            .words
            .iter()
            .chain(&self.top)
            .flat_map(|(lists, _)| lists)
            .map(|l| l.opens)
            .sum::<u64>()
            + self.filters.len() as u64;
        let seeks = self
            .words
            .iter()
            .flat_map(|(lists, _)| lists)
            .map(|l| l.seeks)
            .sum();
        (opens, seeks)
    }

    /// The smallest clause bounds the matches; filters drive a proven-fit
    /// count just as words do. Actual work limits still govern execution.
    fn most_matches(&self) -> u64 {
        let words = self.words.iter().map(|(_, entries)| *entries);
        let filters = self.filters.iter().map(|filter| filter.size);
        words
            .chain(filters)
            .min()
            .unwrap_or(0)
            .min(u64::from(self.reader.max_doc()))
    }

    /// The work of ranking the most matches the segment can hold.
    fn most_work(&self) -> u64 {
        self.probe_lists * SEEK_UNITS + self.most_matches() * self.cost
    }

    /// Counts the chunk's matches into M, and marks T among them with T's
    /// own entries when given; returns how many.
    fn count_chunk(
        &mut self,
        chunk: u32,
        entries: &mut u64,
        top_entries: Option<&mut u64>,
    ) -> tantivy::Result<u64> {
        let max_doc = self.reader.max_doc();
        let lo = chunk * self.chunk;
        let hi = (lo + self.chunk).min(max_doc);
        debug_assert_eq!(self.seen & (1u64 << chunk), 0);
        self.seen |= 1u64 << chunk;
        self.covered += hi - lo;
        let mut candidates = Vec::new();
        for step in 0..self.order.len() {
            match self.order[step] {
                Clause::Word(word) if step == 0 => {
                    decode(
                        &mut self.words[word].0,
                        (lo, hi),
                        entries,
                        &mut self.scratch,
                    )?;
                    for (i, bits) in self.scratch.iter().enumerate() {
                        let mut bits = *bits;
                        while bits != 0 {
                            candidates.push(lo + (i * 64) as DocId + bits.trailing_zeros());
                            bits &= bits - 1;
                        }
                    }
                }
                Clause::Filter(filter) if step == 0 => {
                    #[cfg(test)]
                    FILTER_DROVE.with(|drove| drove.set(drove.get() + 1));
                    let scorer = self.filters[filter].at(lo);
                    while scorer.doc() < hi {
                        candidates.push(scorer.doc());
                        scorer.advance();
                    }
                    *entries += candidates.len() as u64;
                    self.filters[filter].asked = hi;
                }
                Clause::Word(word) => {
                    let (lists, total) = &mut self.words[word];
                    let range = (lo, hi, max_doc);
                    candidates =
                        listed(lists, *total, candidates, range, entries, &mut self.scratch)?;
                }
                Clause::Filter(filter) => {
                    let mut kept = Vec::with_capacity(candidates.len());
                    for doc in candidates {
                        *entries += 1;
                        if self.filters[filter].at(doc).doc() == doc {
                            kept.push(doc);
                        }
                    }
                    candidates = kept;
                }
            }
            if candidates.is_empty() {
                return Ok(0);
            }
        }
        let alive = self.reader.alive_bitset();
        candidates.retain(|&doc| alive.is_none_or(|alive| alive.is_alive(doc)));
        for &doc in &candidates {
            self.matches.insert(doc);
        }
        let found = candidates.len() as u64;
        // T marking: the chunk's matches in every word's first-path lists.
        let Some(entries) = top_entries else {
            return Ok(found);
        };
        for (lists, total) in &mut self.top {
            if candidates.is_empty() {
                break;
            }
            let range = (lo, hi, max_doc);
            candidates = listed(lists, *total, candidates, range, entries, &mut self.scratch)?;
        }
        if !self.top.is_empty() {
            for doc in candidates {
                self.tops.insert(doc);
            }
        }
        Ok(found)
    }
}

/// Marks in `scratch` (bit d - lo) every doc of `lists` in `lo..hi`.
fn decode(
    lists: &mut [ListCursor],
    (lo, hi): (DocId, DocId),
    entries: &mut u64,
    scratch: &mut Vec<u64>,
) -> tantivy::Result<()> {
    scratch.clear();
    scratch.resize(((hi - lo) as usize).div_ceil(64), 0);
    for list in lists {
        list.range((lo, hi), entries, |doc| {
            let bit = (doc - lo) as usize;
            scratch[bit / 64] |= 1 << (bit % 64);
        })?;
    }
    Ok(())
}

/// The candidates (rising, in the chunk `lo..hi` of a segment of `max_doc`)
/// held by any of `lists`, which hold `total` entries in the segment: each
/// candidate is sought in the lists while that costs less than decoding
/// their entries in the chunk.
fn listed(
    lists: &mut [ListCursor],
    total: u64,
    candidates: Vec<DocId>,
    (lo, hi, max_doc): (DocId, DocId, DocId),
    entries: &mut u64,
    scratch: &mut Vec<u64>,
) -> tantivy::Result<Vec<DocId>> {
    let in_chunk = total * u64::from(hi - lo) / u64::from(max_doc);
    let seeks = (candidates.len() * lists.len()) as u64 * SEEK_OVER_DECODE;
    if seeks < in_chunk {
        let mut kept = Vec::with_capacity(candidates.len());
        for doc in candidates {
            for list in lists.iter_mut() {
                if list.contains(doc, entries)? {
                    kept.push(doc);
                    break;
                }
            }
        }
        return Ok(kept);
    }
    decode(lists, (lo, hi), entries, scratch)?;
    let held = |doc: DocId| scratch[(doc - lo) as usize / 64] >> ((doc - lo) % 64) & 1 == 1;
    Ok(candidates.into_iter().filter(|&doc| held(doc)).collect())
}

/// Phase A's result: every segment's M and T, whether A visited every
/// chunk, the entries it decoded and the work of ranking every match.
#[derive(Default)]
pub(super) struct Counted {
    pub(super) tag_keys: bool,
    pub(super) floors: Option<Vec<TextFloor>>,
    pub(super) matches: Vec<BitSet>,
    pub(super) tops: Vec<BitSet>,
    /// Per segment: c_m, and the lists a ranker opens (`SegmentCount`).
    pub(super) costs: Vec<(u64, u64)>,
    pub(super) finished: bool,
    pub(super) coverage: Option<Vec<Coverage>>,
    entries: u64,
    /// List cursors and filter scorers opened, and per-candidate list
    /// membership tests.
    opens: u64,
    seek_tests: u64,
    work: u64,
    /// The tags' path for this search: every segment's tag build, and a
    /// key for every match.
    tags: u64,
    #[cfg(test)]
    tag_parts: [u64; 2],
}

#[derive(Clone)]
pub(super) struct Coverage {
    chunk: u32,
    seen: u64,
    covered: u32,
    max_doc: u32,
}
impl Coverage {
    pub(super) fn contains(&self, doc: DocId) -> bool {
        self.seen & (1u64 << (doc / self.chunk)) != 0
    }
}
impl Counted {
    fn estimated_total(&self) -> usize {
        self.matches
            .iter()
            .zip(self.coverage.as_ref().expect("unfinished spread count"))
            .map(|(m, c)| m.len() as f64 * f64::from(c.max_doc) / f64::from(c.covered.max(1)))
            .sum::<f64>()
            .round() as usize
    }
}

fn count(
    states: &[Arc<TagState>],
    searcher: &Searcher,
    filters: &[Box<dyn Weight>],
    limits: Limits,
) -> tantivy::Result<Counted> {
    let mut segments = searcher
        .segment_readers()
        .iter()
        .map(|reader| SegmentCount::open(states, reader, filters, limits.chunk))
        .collect::<tantivy::Result<Vec<_>>>()?;
    let (mut matches, mut entries) = (0u64, 0u64);
    let mut finished = true;
    let mut top_entries = 0u64;
    #[cfg(not(test))]
    let mut marking = true;
    #[cfg(test)]
    let mut marking = !NO_TOP.with(std::cell::Cell::get);
    let most: u64 = segments.iter().map(SegmentCount::most_work).sum();
    marking &= most > limits.work;
    let planned: u64 = segments.iter().map(|s| s.tag_entries).sum();
    let upper: u64 = segments.iter().map(SegmentCount::most_matches).sum();
    // Only a proven fit keeps today's single pass and its list opens.
    let flat = upper <= limits.matches && planned <= limits.entries;
    let mut stride = if flat { 1 } else { 8 };
    while !flat && stride < CHUNKS && planned / u64::from(stride) > limits.entries {
        stride *= 2;
    }
    // Do not estimate from less than 1/16 coverage. A plan too large
    // for four spread chunks keeps the existing capped forward count and
    // exact fallback rather than multiplying a segment's head slice.
    let flat = flat || stride > CHUNKS / MIN_SAMPLE_CHUNKS;
    if flat {
        stride = 1;
    }
    let (mut opens, mut seeks) = (0, 0);
    'levels: loop {
        for chunk in 0..CHUNKS {
            for segment in &mut segments {
                // A short segment gets at least four spread chunks too (or
                // all its chunks when fewer than four). Each next level adds
                // only unseen chunks, so every cursor remains forward-only.
                let max_stride = 1 << (segment.chunks / MIN_SAMPLE_CHUNKS).max(1).ilog2();
                let step = stride.min(max_stride);
                if chunk >= segment.chunks
                    || !chunk.is_multiple_of(step)
                    || segment.seen & (1u64 << chunk) != 0
                {
                    continue;
                }
                matches += segment.count_chunk(
                    chunk,
                    &mut entries,
                    marking.then_some(&mut top_entries),
                )?;
            }
            marking &= top_entries < limits.entries;
            let left = segments.iter().any(|s| s.covered < s.reader.max_doc());
            if flat && left && (matches >= limits.matches || entries >= limits.entries) {
                finished = false;
                break 'levels;
            }
        }
        if segments.iter().all(|s| s.covered == s.reader.max_doc()) {
            break;
        }
        if matches >= limits.matches || entries >= limits.entries {
            finished = false;
            break;
        }
        // Every level is forward-only. Fresh cursors account for their own
        // actual opens/decodes; nothing is stopped on a frequency prediction.
        for segment in &mut segments {
            let meter = segment.meters();
            opens += meter.0;
            seeks += meter.1;
            let mut next = SegmentCount::open(states, segment.reader, filters, limits.chunk)?;
            std::mem::swap(&mut next.matches, &mut segment.matches);
            std::mem::swap(&mut next.tops, &mut segment.tops);
            next.seen = segment.seen;
            next.covered = segment.covered;
            *segment = next;
        }
        stride /= 2;
    }
    for segment in &segments {
        let meter = segment.meters();
        opens += meter.0;
        seeks += meter.1;
    }
    let coverage = (!flat && !finished).then(|| {
        segments
            .iter()
            .map(|s| Coverage {
                chunk: s.chunk,
                seen: s.seen,
                covered: s.covered,
                max_doc: s.reader.max_doc(),
            })
            .collect()
    });
    // Ranking opens each of a segment's K lists once when it has a match
    // (130 units an open, as a seek), then pays c_m per match.
    let work = segments
        .iter()
        .filter(|segment| segment.matches.len() > 0)
        .map(|segment| {
            segment.probe_lists * SEEK_UNITS + segment.matches.len() as u64 * segment.cost
        })
        .sum();
    let tag_parts = segments.iter().fold([0; 2], |[entries, keys], segment| {
        let matches = segment.matches.len() as u64;
        [
            entries + segment.tag_entries,
            keys + matches * segment.key_cost,
        ]
    });
    let tags = (tag_parts[0] * TAG_ENTRY_MILLIUNITS + tag_parts[1] * TAG_KEY_MILLIUNITS) / 1_000;
    Ok(Counted {
        tag_keys: false,
        floors: None,
        opens,
        seek_tests: seeks,
        costs: segments
            .iter()
            .map(|segment| (segment.cost, segment.opens))
            .collect(),
        tops: segments
            .iter_mut()
            .map(|segment| {
                let top = std::mem::replace(&mut segment.tops, BitSet::with_max_value(1));
                if marking {
                    top
                } else {
                    BitSet::with_max_value(top.max_value())
                }
            })
            .collect(),
        matches: segments
            .into_iter()
            .map(|segment| segment.matches)
            .collect(),
        finished,
        coverage,
        entries,
        work,
        tags,
        #[cfg(test)]
        tag_parts,
    })
}

#[cfg(test)]
thread_local! { pub(crate) static PROBE_LIVE: std::cell::Cell<(usize,usize,usize)> = const { std::cell::Cell::new((0,0,0)) }; }

/// Membership and tag bits of a counted match, per word, from its lists
/// directly: one seek per list, records asked in rising order. No tag is
/// built.
pub(crate) struct Probe {
    /// Per word: every planned list (matching and label-only) and its bits.
    words: Vec<Vec<(SegmentPostings, u32)>>,
    initial: Vec<Vec<SegmentPostings>>,
    positions: Vec<Vec<Vec<usize>>>,
    asked: DocId,
    seeks: u64,
    stats: Arc<CountStats>,
}

impl Probe {
    /// A cheap text-quality source: every word occurs on the same path.
    /// Prefer the least common such path, without decoding any positions.
    /// This only changes candidate order; it never removes other matches.
    pub(super) fn candidates(
        &mut self,
        matches: &BitSet,
        work: &mut membership::Budget,
    ) -> Option<BitSet> {
        let path = (0..self.positions.first()?.len())
            .filter_map(|path| {
                let mut bound = u64::MAX;
                for (word, paths) in self.positions.iter().enumerate() {
                    if paths[path].is_empty() {
                        return None;
                    }
                    let frequency = paths[path]
                        .iter()
                        .map(|&i| u64::from(self.words[word][i].0.doc_freq()))
                        .sum::<u64>();
                    bound = bound.min(frequency);
                }
                Some((bound, path))
            })
            .min()?
            .1;
        self.asked = TERMINATED;
        let words = u64::from(matches.max_value()).div_ceil(64);
        if !work.charge(words * 4) {
            return None;
        }
        let mut candidates = matches.clone();
        for (word, paths) in self.positions.iter().enumerate() {
            if !work.charge(words * 4) {
                return None;
            }
            let mut found = BitSet::with_max_value(matches.max_value());
            for &list in &paths[path] {
                let postings = &mut self.words[word][list].0;
                while postings.doc() != TERMINATED {
                    if !work.charge(2) {
                        self.asked = TERMINATED;
                        return None;
                    }
                    if matches.contains(postings.doc()) {
                        found.insert(postings.doc());
                    }
                    postings.advance();
                }
            }
            let mut both = BitSet::with_max_value(matches.max_value());
            for bucket in 0..words as u32 {
                for bit in candidates.tinyset(bucket).intersect(found.tinyset(bucket)) {
                    if !work.charge(1) {
                        return None;
                    }
                    both.insert(bucket * 64 + bit);
                }
            }
            candidates = both;
        }
        // The page ranker reuses these same opened lists. Its next tags()
        // call rewinds them through the ordinary backwards-doc mechanism.
        self.asked = TERMINATED;
        Some(candidates)
    }

    pub(super) fn open(
        states: &[Arc<TagState>],
        reader: &SegmentReader,
        stats: Arc<CountStats>,
        tag_proximity: bool,
    ) -> tantivy::Result<Self> {
        let mut words = Vec::with_capacity(states.len());
        let mut positions = Vec::with_capacity(states.len());
        for state in states {
            let planned = state.planned_lists(reader).ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("probe: word plan already consumed".into())
            })?;
            let search = reader.inverted_index(state.spec.search_field)?;
            let exact = reader.inverted_index(state.spec.exact_field)?;
            let positional = if tag_proximity {
                state.positions(reader)?
            } else {
                Arc::new(Vec::new())
            };
            let identity = |search, info: &TermInfo| {
                (
                    search,
                    info.postings_range.clone(),
                    info.positions_range.clone(),
                    info.doc_freq,
                )
            };
            let mut by_list = HashMap::new();
            for list in positional.iter() {
                by_list
                    .entry(identity(list.on_search, &list.info))
                    .or_insert_with(Vec::new)
                    .push(list.path);
            }
            let mut by_path = vec![Vec::new(); state.spec.paths.len()];
            let mut lists = Vec::with_capacity(planned.len());
            for (on_search, info, bits, _) in planned {
                let index = if on_search { &search } else { &exact };
                let paths = by_list
                    .remove(&identity(on_search, &info))
                    .unwrap_or_default();
                let option = if tag_proximity && !paths.is_empty() {
                    for path in paths {
                        by_path[path].push(lists.len());
                    }
                    #[cfg(test)]
                    PROBE_LIVE.with(|v| {
                        let (live, peak, pos) = v.get();
                        v.set((live, peak, pos + 1));
                    });
                    IndexRecordOption::WithFreqsAndPositions
                } else {
                    IndexRecordOption::Basic
                };
                lists.push((index.read_postings_from_terminfo(&info, option)?, bits));
            }
            if tag_proximity && by_path.iter().map(Vec::len).sum::<usize>() != positional.len() {
                return Err(tantivy::TantivyError::InvalidArgument(
                    "probe position list missing from tag plan".into(),
                ));
            }
            words.push(lists);
            positions.push(by_path);
        }
        let initial = words
            .iter()
            .map(|word| word.iter().map(|(p, _)| p.clone()).collect())
            .collect();
        #[cfg(test)]
        PROBE_LIVE.with(|v| {
            let (live, peak, pos) = v.get();
            v.set((live + 1, peak.max(live + 1), pos));
        });
        Ok(Probe {
            words,
            initial,
            positions,
            asked: 0,
            seeks: 0,
            stats,
        })
    }

    pub(super) fn position_lists(&self, word: usize) -> &[Vec<usize>] {
        &self.positions[word]
    }

    pub(super) fn positions(
        &mut self,
        word: usize,
        list: usize,
        doc: DocId,
        out: &mut Vec<u32>,
    ) -> bool {
        debug_assert_eq!(self.asked, doc);
        let postings = &mut self.words[word][list].0;
        // A tag may already be final without advancing this position list.
        // Reuse the same cursor, seeking it only when positions are needed.
        if postings.doc() < doc {
            postings.seek(doc);
            self.seeks += 1;
        }
        if postings.doc() != doc {
            return false;
        }
        postings.append_positions_with_offset(0, out);
        true
    }

    /// Each word's tag for `doc`, into `tags`, as the tag build would give.
    pub(crate) fn tags(&mut self, doc: DocId, tags: &mut [u32]) {
        if doc < self.asked {
            for (word, initial) in self.words.iter_mut().zip(&self.initial) {
                for ((postings, _), start) in word.iter_mut().zip(initial) {
                    postings.clone_from(start);
                }
            }
        }
        self.asked = doc;
        for (tag, lists) in tags.iter_mut().zip(&mut self.words) {
            *tag = 0;
            for (postings, bits) in lists.iter_mut() {
                // Even a match cannot change the complete packed tag. This
                // preserves all typo lanes and exactness flags, not just the
                // winning text tier. Positions advance independently below.
                if merge(*tag, *bits) == *tag {
                    continue;
                }
                if postings.doc() < doc {
                    postings.seek(doc);
                    self.seeks += 1;
                }
                if postings.doc() == doc {
                    *tag = merge(*tag, *bits);
                }
            }
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        #[cfg(test)]
        PROBE_LIVE.with(|v| {
            let (live, peak, pos) = v.get();
            v.set((live - 1, peak, pos));
        });
        self.stats.seeks.fetch_add(self.seeks, Ordering::Relaxed);
    }
}

/// Iterates a segment's counted matches in rising order.
pub(crate) fn each_match(matches: BitSet, mut each: impl FnMut(DocId)) {
    let mut docs = BitSetDocSet::from(matches);
    while docs.doc() != TERMINATED {
        each(docs.doc());
        docs.advance();
    }
}
