//! Top bucket, then walk (piece P1, second slice, of the stop-early design:
//! handoffs `2026-12-06_search_stop_early_design.md` §1 B.2 and B.4).
//!
//! For a count that finished with more matches than the work W ranks. M is
//! complete, so nbHits stays exact and membership is one M bit. B.2: when T
//! (`count_rank`'s top bucket) fits half of W, every record of T is ranked
//! first. B.4: each segment then walks its static order (custom ranking,
//! then objectID) over the matches not yet ranked, in rounds of 16 ranked
//! records per segment, doubling, at most P_s records walked per segment,
//! fixed before the walk and independent of the window. After T and after
//! each round the page is proved when every segment's floor (each text part
//! at its best in that segment, the static parts of its next record) loses
//! to the worst held key. Otherwise the walk stops on its budget and the
//! page is the best full keys among T and the walked records; it never
//! holds fewer than min(window, matches).
use super::count_rank::{Counted, Probe, SEEK_UNITS};
use super::fast::{FastRankingSegment, GlobalRankKey, TextFloor};
use super::tagged_route::Routed;
use super::tagged_word::text_floor;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tantivy::{DocAddress, DocId, Searcher, SegmentReader};
use tantivy_common::BitSet;

/// Matches a segment ranks in its first round; each next round doubles.
const FIRST_ROUND: usize = 16;

/// How the walk stopped; `CountStats::walk_stop` holds its index plus one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Stop {
    /// Proved right after ranking T, before any round.
    Top,
    Proved,
    Budget,
}

/// A part of the floor, for the mutant tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum Part {
    Typo,
    Proximity,
    Attribute,
    Exact,
    /// The exact floor without its `typo == 0` condition.
    ExactAtAnyTypo,
    /// The first static part's value dropped (`floor_key`).
    Static,
}

#[cfg(test)]
thread_local! {
    /// Makes one part of every floor tighter than true, which a parity test
    /// must catch.
    pub(crate) static MUTANT: std::cell::Cell<Option<Part>> = const { std::cell::Cell::new(None) };
    /// Per segment of the last walk on this thread: records walked, P_s,
    /// matches the walk ranked and records of T ranked before it.
    pub(crate) static WALKED: std::cell::RefCell<Vec<Walked>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Walked {
    pub walked: u64,
    pub budget: u64,
    pub ranked: u64,
    pub top: u64,
}

/// The best `window` keys met, the worst on top.
type Held = BinaryHeap<Reverse<(GlobalRankKey, DocAddress)>>;

fn offer(held: &mut Held, window: usize, hit: (GlobalRankKey, DocAddress)) {
    let hit = Reverse(hit);
    if held.len() < window {
        held.push(hit);
    } else if held.peek().is_some_and(|worst| hit < *worst) {
        *held.peek_mut().expect("peeked") = hit;
    }
}

/// One segment's walk over its static order.
struct Walk<'a> {
    reader: &'a SegmentReader,
    ordinal: u32,
    order: Arc<Vec<DocId>>,
    matches: BitSet,
    /// T, when ranked before the walk.
    ranked: Option<BitSet>,
    /// The next position in `order`, and positions walked (one M bit each).
    at: usize,
    walked: u64,
    /// P_s.
    budget: u64,
    /// Matches not yet ranked, and those the walk ranked.
    left: u64,
    ranked_here: u64,
    floor: TextFloor,
    /// Builds floor keys; holds no tag.
    keys: FastRankingSegment,
}

impl Walk<'_> {
    fn unranked(&self, doc: DocId) -> bool {
        self.matches.contains(doc) && !self.ranked.as_ref().is_some_and(|t| t.contains(doc))
    }

    /// Walks to the next unranked match, within P_s unless `past`.
    fn skip(&mut self, past: bool) {
        while self.left > 0 && (past || self.walked < self.budget) {
            if self.unranked(self.order[self.at]) {
                return;
            }
            self.at += 1;
            self.walked += 1;
        }
    }

    /// The next `size` unranked matches, within P_s unless `past`.
    fn take(&mut self, size: usize, past: bool) -> Vec<DocId> {
        let mut docs = Vec::new();
        while docs.len() < size && self.left > 0 && (past || self.walked < self.budget) {
            let doc = self.order[self.at];
            self.at += 1;
            self.walked += 1;
            if self.unranked(doc) {
                docs.push(doc);
                self.left -= 1;
                self.ranked_here += 1;
            }
        }
        docs
    }

    /// No match left here can beat `worst`: the floor at the next position
    /// (every later record is no better by its static parts) loses to it.
    fn beaten_by(&self, worst: &GlobalRankKey) -> bool {
        self.left == 0 || self.keys.floor_key(self.order[self.at], self.floor) < *worst
    }
}

/// P_s: this segment's share of the walk's work over the cost of a walked
/// record at the segment's density (one M bit, and c_m for a match), after
/// a ranker's opens (`opens`: lists, position lists, static columns) for
/// each round that can reach it.
fn budget(share: u64, max_doc: u64, left: u64, (cost, opens): (u64, u64)) -> u64 {
    let per = max_doc + left * cost;
    let reach = share * max_doc / per;
    let ranked = reach * left / max_doc;
    let rounds = u64::from(u64::BITS - (ranked / FIRST_ROUND as u64 + 1).leading_zeros());
    share.saturating_sub(rounds * opens * SEEK_UNITS) * max_doc / per
}

impl Routed {
    /// The best `window` matches by B.2 and B.4, or `None` when the key has
    /// a part the floor cannot bound, or a segment the walk needs has no
    /// sorted static order yet (it is sorted in the background, never here):
    /// the tags' path then ranks.
    pub(super) fn top_then_walk(
        &self,
        searcher: &Searcher,
        window: usize,
        counted: Counted,
        work: u64,
    ) -> tantivy::Result<Option<Vec<(GlobalRankKey, DocAddress)>>> {
        if !self.computer.walks() {
            return Ok(None);
        }
        let Counted {
            matches,
            tops,
            costs,
            ..
        } = counted;
        let readers = searcher.segment_readers();
        // Each ranker also opens the key's static columns.
        let costs: Vec<(u64, u64)> = costs
            .into_iter()
            .zip(readers)
            .map(|((cost, opens), reader)| (cost, opens + self.computer.static_columns(reader)))
            .collect();
        let top_work: u64 = tops
            .iter()
            .zip(&costs)
            .filter(|(top, _)| top.len() > 0)
            .map(|(top, (cost, opens))| opens * SEEK_UNITS + top.len() as u64 * cost)
            .sum();
        let rank_top = top_work > 0 && top_work <= work / 2;
        let lefts: Vec<u64> = matches
            .iter()
            .zip(&tops)
            .map(|(matches, top)| (matches.len() - if rank_top { top.len() } else { 0 }) as u64)
            .collect();
        // A segment with nothing left to walk needs no order.
        let mut orders = Vec::with_capacity(readers.len());
        for (reader, left) in readers.iter().zip(&lefts) {
            orders.push(match left {
                0 => Some(Arc::default()),
                _ => self.computer.cached_static_order(reader)?,
            });
        }
        let Some(orders) = orders.into_iter().collect::<Option<Vec<Arc<Vec<DocId>>>>>() else {
            return Ok(None);
        };
        let probe =
            |reader: &SegmentReader| Probe::open(&self.states, reader, Arc::clone(&self.count));
        let mut held = Held::new();
        if rank_top {
            for hit in self
                .computer
                .rank_counted(searcher, window, tops.clone(), probe)?
            {
                offer(&mut held, window, hit);
            }
        }
        let share = work - if rank_top { top_work } else { 0 };
        let all: u64 = readers
            .iter()
            .map(|r| u64::from(r.max_doc()))
            .sum::<u64>()
            .max(1);
        let total: u64 = matches.iter().map(|m| m.len() as u64).sum();
        let mut walks = Vec::with_capacity(readers.len());
        let segments = readers.iter().zip(matches).zip(tops).zip(lefts).zip(orders);
        for (ordinal, ((((reader, matches), top), left), order)) in segments.enumerate() {
            let max_doc = u64::from(reader.max_doc()).max(1);
            // The floor keys' ranker opens the static columns once.
            let columns = self.computer.static_columns(reader);
            let share = (share * max_doc / all).saturating_sub(columns * SEEK_UNITS);
            walks.push(Walk {
                reader,
                ordinal: ordinal as u32,
                order,
                budget: budget(share, max_doc, left, costs[ordinal]),
                ranked: rank_top.then_some(top),
                matches,
                at: 0,
                walked: 0,
                left,
                ranked_here: 0,
                floor: self.floor(reader)?,
                keys: self.computer.ranker(reader, None)?,
            });
        }
        let (mut size, mut rounds) = (FIRST_ROUND, 0u64);
        let stop = loop {
            if self.proved(&mut walks, &held, window) {
                break if rounds == 0 && rank_top {
                    Stop::Top
                } else {
                    Stop::Proved
                };
            }
            if walks
                .iter()
                .all(|walk| walk.left == 0 || walk.walked >= walk.budget)
            {
                break Stop::Budget;
            }
            for walk in &mut walks {
                let docs = walk.take(size, false);
                self.rank(walk, docs, &mut held, window)?;
            }
            rounds += 1;
            size *= 2;
        };
        // Never empty: past P_s until the page holds min(window, matches).
        let need = window.min(total as usize);
        while held.len() < need && walks.iter().any(|walk| walk.left > 0) {
            for walk in &mut walks {
                walk.skip(true);
                let docs = walk.take(need - held.len(), true);
                self.rank(walk, docs, &mut held, window)?;
            }
        }
        self.computer.check_errors()?;
        #[cfg(test)]
        WALKED.with(|walked| {
            *walked.borrow_mut() = walks
                .iter()
                .map(|w| Walked {
                    walked: w.walked,
                    budget: w.budget,
                    ranked: w.ranked_here,
                    top: w.ranked.as_ref().map_or(0, |top| top.len() as u64),
                })
                .collect();
        });
        let stats = &self.count;
        stats.walk_stop.store(stop as u64 + 1, Ordering::Relaxed);
        let walked = walks.iter().map(|walk| walk.walked).sum();
        stats.walked.store(walked, Ordering::Relaxed);
        stats.rounds.store(rounds, Ordering::Relaxed);
        Ok(Some(
            held.into_sorted_vec()
                .into_iter()
                .map(|Reverse(hit)| hit)
                .collect(),
        ))
    }

    /// Every match is ranked, or the page is full and no segment can beat
    /// its worst key.
    fn proved(&self, walks: &mut [Walk<'_>], held: &Held, window: usize) -> bool {
        for walk in walks.iter_mut() {
            walk.skip(false);
        }
        if walks.iter().all(|walk| walk.left == 0) {
            return true;
        }
        let Some(Reverse((worst, _))) = held.peek().filter(|_| held.len() >= window) else {
            return window == 0;
        };
        walks.iter().all(|walk| walk.beaten_by(worst))
    }

    /// Ranks the records in rising order, with a probe opened for them.
    fn rank(
        &self,
        walk: &Walk<'_>,
        mut docs: Vec<DocId>,
        held: &mut Held,
        window: usize,
    ) -> tantivy::Result<()> {
        if docs.is_empty() {
            return Ok(());
        }
        docs.sort_unstable();
        let probe = Probe::open(&self.states, walk.reader, Arc::clone(&self.count))?;
        let mut ranker = self.computer.ranker(walk.reader, Some(probe))?;
        for doc in docs {
            let key = ranker.key(doc);
            offer(held, window, (key, DocAddress::new(walk.ordinal, doc)));
        }
        Ok(())
    }

    /// The segment's text floor: the best typo tier and attribute its lists
    /// name (`text_floor`), exact at 0 unless no typo-0 match can be exact,
    /// and proximity at `minProximity` per
    /// neighbouring pair of words with position lists on a common path, 100
    /// for any other pair, as `TagPositions` sums them.
    fn floor(&self, reader: &SegmentReader) -> tantivy::Result<TextFloor> {
        let plan = self.computer.plan();
        let mut bits = Vec::with_capacity(self.states.len());
        let mut paths = Vec::with_capacity(self.states.len());
        for state in &self.states {
            let lists = state.planned_lists(reader).ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("walk: word plan already consumed".into())
            })?;
            bits.push(lists.iter().map(|list| list.2).collect::<Vec<_>>());
            let positions = state.positions(reader)?;
            paths.push(positions.iter().map(|list| list.path).collect::<Vec<_>>());
        }
        let (typo, attribute, inexact) = text_floor(plan, &bits);
        let proximity = paths
            .windows(2)
            .map(|pair| {
                if pair[0].iter().any(|path| pair[1].contains(path)) {
                    plan.effective_min_proximity
                } else {
                    100
                }
            })
            .sum::<u32>()
            .min(255);
        #[allow(unused_mut)]
        let mut floor = TextFloor {
            typo,
            proximity,
            attribute,
            // Typo ranks first: a match at typo 0 is not exact, and one at a
            // higher tier loses to the floor whatever its exactness.
            exact: u32::from(inexact && typo == 0 && self.computer.typo_before_exact()),
        };
        #[cfg(test)]
        match MUTANT.with(std::cell::Cell::get) {
            Some(Part::Typo) => floor.typo = u32::MAX,
            Some(Part::Proximity) => floor.proximity = u32::MAX,
            Some(Part::Attribute) => floor.attribute = u32::MAX,
            Some(Part::Exact) => floor.exact = u32::MAX,
            Some(Part::ExactAtAnyTypo) => {
                floor.exact = u32::from(inexact && self.computer.typo_before_exact())
            }
            Some(Part::Static) | None => {}
        }
        Ok(floor)
    }
}
