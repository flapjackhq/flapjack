//! Count, then rank (piece P1, first slice, of the stop-early design:
//! handoffs `2026-12-06_search_stop_early_design.md` §1, A and B.1).
//!
//! Phase A counts a routed search's matches in record order: per segment,
//! the intersection of each word's planned matching lists (their union is
//! the word's match, as its tag is) and the filters, driven from the
//! smallest clause, into a match bitset M. Segments of at least 4,096
//! records are cut into at most 64 chunks of at least 4,096 records,
//! visited in record order round-robin across segments, and A stops after
//! the round in which it reaches the match or entry cap. List cursors and
//! filter scorers only move forward: none is reopened or rebuilt. B.1: when A finished and every match fits the work W, each
//! match is ranked by seeking its K lists directly (`Probe`: membership and
//! tag bits in one pass, no tag built), positions through `TagPositions`.
//! Otherwise the search takes the tags' path, unchanged; nothing estimates.
use super::fast::GlobalRankKey;
use super::tagged_route::Routed;
use super::tagged_word::{merge, TagState, TaggedWordQuery};
use crate::error::Result;
use crate::types::TagExecution;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tantivy::postings::{BlockSegmentPostings, SegmentPostings, TermInfo};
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
/// Work units (about 1 ns each) for ranking every match.
pub(crate) const WORK: u64 = 20_000_000;
/// A match's cost: one block read per list seek, one position record per
/// position list, and the key with its static values.
const SEEK_UNITS: u64 = 130;
const POSITION_UNITS: u64 = 21;
const MATCH_UNITS: u64 = 400;
const CHUNKS: u32 = 64;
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
}

impl CountStats {
    pub(crate) fn report(&self, words: TagExecution) -> TagExecution {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        TagExecution {
            counted: load(&self.counted),
            ranked_all: load(&self.ranked_all),
            count_entries: load(&self.entries),
            count_opens: load(&self.opens),
            count_seek_tests: load(&self.seek_tests),
            probe_seeks: load(&self.seeks),
            ..words
        }
    }
}

type Ranked = (usize, Vec<(GlobalRankKey, DocAddress)>);

impl Routed {
    /// Count, then rank every match when that is cheap: the match count and
    /// the best `window` matches, exactly as the tags rank them. `None`
    /// keeps the tags' path: the query is not the words and filters alone,
    /// the count did not finish, or the matches do not fit the work.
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
            return Ok(None);
        };
        let limits = Limits::current();
        let filters = filters
            .into_iter()
            .map(|filter| filter.weight(EnableScoring::disabled_from_searcher(searcher)))
            .collect::<tantivy::Result<Vec<_>>>()?;
        self.count.counted.store(1, Ordering::Relaxed);
        #[cfg(test)]
        let started = std::time::Instant::now();
        let counted = count(&self.states, searcher, &filters, limits)?;
        #[cfg(test)]
        super::tagged_route::note_time("count", started);
        self.count.entries.store(counted.entries, Ordering::Relaxed);
        self.count.opens.store(counted.opens, Ordering::Relaxed);
        let seek_tests = &self.count.seek_tests;
        seek_tests.store(counted.seek_tests, Ordering::Relaxed);
        if !counted.finished || counted.work > limits.work {
            return Ok(None);
        }
        let matches = counted.matches;
        #[cfg(test)]
        let started = std::time::Instant::now();
        let records = matches.iter().map(|m| m.len()).sum();
        let ranked = self
            .computer
            .rank_counted(searcher, window, matches, |reader| {
                Probe::open(&self.states, reader, Arc::clone(&self.count))
            })?;
        #[cfg(test)]
        super::tagged_route::note_time("rank", started);
        self.count.ranked_all.store(1, Ordering::Relaxed);
        Ok(Some((records, ranked)))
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
    filters: Vec<FilterCursor>,
    order: Vec<Clause>,
    chunk: u32,
    chunks: u32,
    matches: BitSet,
    /// The design's c_m here: K list seeks, the position lists, the key.
    cost: u64,
    /// K: the lists the probe opens here, once, if the segment has a match.
    probe_lists: u64,
    scratch: Vec<u64>,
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
        let mut words = Vec::with_capacity(states.len());
        for state in states {
            let planned = state.planned_lists(reader).ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("count: word plan already consumed".into())
            })?;
            let search = reader.inverted_index(state.spec.search_field)?;
            let exact = reader.inverted_index(state.spec.exact_field)?;
            lists += planned.len() as u64;
            positions += state.positions(reader)?.len() as u64;
            let mut entries = 0u64;
            let cursors = planned
                .into_iter()
                .filter(|(_, _, _, label_only)| !label_only)
                .map(|(on_search, info, _, _)| {
                    entries += u64::from(info.doc_freq);
                    let index = if on_search { &search } else { &exact };
                    ListCursor::new(Arc::clone(index), info)
                })
                .collect();
            words.push((cursors, entries));
        }
        let probe_lists = lists - filters.len() as u64;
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
            filters,
            order: order.into_iter().map(|(_, clause)| clause).collect(),
            chunk,
            chunks: max_doc.div_ceil(chunk),
            matches: BitSet::with_max_value(max_doc.max(1)),
            cost: lists * SEEK_UNITS + positions * POSITION_UNITS + MATCH_UNITS,
            probe_lists,
            scratch: Vec::new(),
        })
    }

    /// Marks in `scratch` (bit d - lo) every doc of the word in `lo..hi`.
    fn decode_word(
        &mut self,
        word: usize,
        range: (DocId, DocId),
        entries: &mut u64,
    ) -> tantivy::Result<()> {
        let lo = range.0;
        self.scratch.clear();
        self.scratch
            .resize(((range.1 - range.0) as usize).div_ceil(64), 0);
        let scratch = &mut self.scratch;
        for list in &mut self.words[word].0 {
            list.range(range, entries, |doc| {
                let bit = (doc - lo) as usize;
                scratch[bit / 64] |= 1 << (bit % 64);
            })?;
        }
        Ok(())
    }

    fn in_scratch(&self, lo: DocId, doc: DocId) -> bool {
        let bit = (doc - lo) as usize;
        self.scratch[bit / 64] >> (bit % 64) & 1 == 1
    }

    /// Counts the chunk's matches into M; returns how many.
    fn count_chunk(&mut self, chunk: u32, entries: &mut u64) -> tantivy::Result<u64> {
        let max_doc = self.reader.max_doc();
        let lo = chunk * self.chunk;
        let hi = (lo + self.chunk).min(max_doc);
        let mut candidates = Vec::new();
        for step in 0..self.order.len() {
            match self.order[step] {
                Clause::Word(word) if step == 0 => {
                    self.decode_word(word, (lo, hi), entries)?;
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
                    let (lists, word_entries) = &self.words[word];
                    let in_chunk = word_entries * u64::from(hi - lo) / u64::from(max_doc);
                    let seeks = (candidates.len() * lists.len()) as u64 * SEEK_OVER_DECODE;
                    if seeks < in_chunk {
                        let mut kept = Vec::with_capacity(candidates.len());
                        for doc in candidates {
                            let mut hit = false;
                            for list in &mut self.words[word].0 {
                                if list.contains(doc, entries)? {
                                    hit = true;
                                    break;
                                }
                            }
                            if hit {
                                kept.push(doc);
                            }
                        }
                        candidates = kept;
                    } else {
                        self.decode_word(word, (lo, hi), entries)?;
                        candidates.retain(|&doc| self.in_scratch(lo, doc));
                    }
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
        let mut found = 0;
        for doc in candidates {
            if alive.is_none_or(|alive| alive.is_alive(doc)) {
                self.matches.insert(doc);
                found += 1;
            }
        }
        Ok(found)
    }
}

/// Phase A's result: every segment's M, whether A visited every chunk, the
/// entries it decoded and the work of ranking every match.
struct Counted {
    matches: Vec<BitSet>,
    finished: bool,
    entries: u64,
    /// List cursors and filter scorers opened, and per-candidate list
    /// membership tests.
    opens: u64,
    seek_tests: u64,
    work: u64,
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
    // Record order: every cursor and scorer only moves forward, and this
    // slice estimates nothing, so a spread order would buy nothing. The
    // sampling slice wants an evenly spread sample: it should visit level
    // by level, ascending within each (0 | 32 | 16, 48 | 8, 24, 40, 56 |
    // ...), which keeps that spread with 5 backward steps instead of 31.
    for chunk in 0..CHUNKS {
        for segment in &mut segments {
            if chunk < segment.chunks {
                matches += segment.count_chunk(chunk, &mut entries)?;
            }
        }
        let left = segments.iter().any(|segment| chunk + 1 < segment.chunks);
        if left && (matches >= limits.matches || entries >= limits.entries) {
            finished = false;
            break;
        }
    }
    // Ranking opens each of a segment's K lists once when it has a match
    // (130 units an open, as a seek), then pays c_m per match.
    let work = segments
        .iter()
        .filter(|segment| segment.matches.len() > 0)
        .map(|segment| {
            segment.probe_lists * SEEK_UNITS + segment.matches.len() as u64 * segment.cost
        })
        .sum();
    let lists = || {
        segments
            .iter()
            .flat_map(|segment| &segment.words)
            .flat_map(|(lists, _)| lists)
    };
    // Filter scorers are built once per segment, at open.
    let filter_opens = (segments.len() * filters.len()) as u64;
    Ok(Counted {
        opens: lists().map(|list| list.opens).sum::<u64>() + filter_opens,
        seek_tests: lists().map(|list| list.seeks).sum(),
        matches: segments
            .into_iter()
            .map(|segment| segment.matches)
            .collect(),
        finished,
        entries,
        work,
    })
}

/// Membership and tag bits of a counted match, per word, from its lists
/// directly: one seek per list, records asked in rising order. No tag is
/// built.
pub(crate) struct Probe {
    /// Per word: every planned list (matching and label-only) and its bits.
    words: Vec<Vec<(SegmentPostings, u32)>>,
    seeks: u64,
    stats: Arc<CountStats>,
}

impl Probe {
    fn open(
        states: &[Arc<TagState>],
        reader: &SegmentReader,
        stats: Arc<CountStats>,
    ) -> tantivy::Result<Self> {
        let mut words = Vec::with_capacity(states.len());
        for state in states {
            let planned = state.planned_lists(reader).ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("probe: word plan already consumed".into())
            })?;
            let search = reader.inverted_index(state.spec.search_field)?;
            let exact = reader.inverted_index(state.spec.exact_field)?;
            let mut lists = Vec::with_capacity(planned.len());
            for (on_search, info, bits, _) in planned {
                let index = if on_search { &search } else { &exact };
                lists.push((
                    index.read_postings_from_terminfo(&info, IndexRecordOption::Basic)?,
                    bits,
                ));
            }
            words.push(lists);
        }
        Ok(Probe {
            words,
            seeks: 0,
            stats,
        })
    }

    /// Each word's tag for `doc`, into `tags`, as the tag build would give.
    pub(crate) fn tags(&mut self, doc: DocId, tags: &mut [u32]) {
        for (tag, lists) in tags.iter_mut().zip(&mut self.words) {
            *tag = 0;
            for (postings, bits) in lists.iter_mut() {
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
