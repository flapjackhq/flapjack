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
//! to the worst held key. Sparse complete multi-segment walks can instead
//! merge their next full-key bounds globally, charging actual bitmap visits,
//! key work and opens to the same allowance; position state stays per segment.
//! Otherwise the walk stops on its budget and the
//! page is the best full keys among T and the walked records; it never
//! holds fewer than min(window, matches). After a count-limit stop, M covers
//! spread ranges only; the same walk tests unknown records against postings
//! and numeric columns, charging those tests and reserving a counted-page fill.
use super::count_rank::membership::{Budget, Membership};
use super::count_rank::{Counted, Coverage, Probe, SEEK_UNITS};
use super::fast::{
    FastRankingComputer, FastRankingSegment, GlobalRankKey, LocalRankKey, TextFloor,
};
use super::tagged_route::Routed;
use super::tagged_word::text_floor;
use crate::query::executor::CollectorFallback;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tantivy::query::BitSetDocSet;
use tantivy::{DocAddress, DocId, Searcher, SegmentReader};
use tantivy::{DocSet, TERMINATED};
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
    pub(crate) static OPEN_CHARGES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(crate) static RANKER_OPENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Makes one part of every floor tighter than true, which a parity test
    /// must catch.
    pub(crate) static MUTANT: std::cell::Cell<Option<Part>> = const { std::cell::Cell::new(None) };
    /// Per segment of the last walk on this thread: records walked, P_s,
    /// matches the walk ranked and records of T ranked before it.
    pub(crate) static WALKED: std::cell::RefCell<Vec<Walked>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Lower and consume one segment's startup allowance with a successful
    /// exact charge, leaving its order untested and no explicit abort flag.
    pub(crate) static SAMPLE_LIMIT: std::cell::Cell<Option<(u32, u64)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Walked {
    pub walked: u64,
    pub budget: u64,
    pub ranked: u64,
    pub top: u64,
    pub aborted: bool,
    pub explicit_aborted: bool,
    pub sample_work: Option<(u64, u64)>,
    pub max_doc: u32,
    pub full_page: bool,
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
    /// Candidates already ranked by the additional text-priority pass.
    seen: Option<BitSet>,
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
    ranker: Option<FastRankingSegment>,
    tag_keys: bool,
    local: BinaryHeap<Reverse<LocalRankKey>>,
    sample: Option<Sample>,
    frontier: Option<Frontier>,
}

struct Frontier {
    work: Budget,
    cost: u64,
    opens: u64,
}

struct Sample {
    coverage: Coverage,
    members: Membership,
    work: Budget,
    cost: u64,
    opens: u64,
    aborted: bool,
    /// First known match dropped by the key budget, before static priority
    /// is replaced by doc order for ranking. Membership gaps rewind `at`.
    unranked_doc: Option<DocId>,
}

impl Walk<'_> {
    fn release_finished(&mut self, held: &Held, window: usize) {
        // An incomplete unsampled page still needs this probe in fill_page.
        let finished_budget = self.at_budget() && (self.sample.is_some() || held.len() >= window);
        // The frontier already computes this segment's next bound. Reuse it
        // there instead of decoding the same full key again after each batch.
        let proved = self.frontier.is_none() && self.cannot_improve(held, window);
        if self.exhausted() || finished_budget || proved {
            self.ranker = None;
        }
    }

    fn unranked(&self, doc: DocId) -> bool {
        !self.reader.is_deleted(doc)
            && !self.ranked.as_ref().is_some_and(|t| t.contains(doc))
            && !self.seen.as_ref().is_some_and(|t| t.contains(doc))
            && (self
                .sample
                .as_ref()
                .is_some_and(|s| !s.coverage.contains(doc))
                || self.matches.contains(doc))
    }

    /// Walks to the next unranked match, within P_s unless `past`.
    fn exhausted(&self) -> bool {
        if self.sample.is_some() {
            self.at == self.order.len()
        } else {
            self.left == 0
        }
    }
    fn at_budget(&self) -> bool {
        if let Some(frontier) = &self.frontier {
            return frontier.work.spent >= frontier.work.limit;
        }
        self.sample
            .as_ref()
            .map_or(self.walked >= self.budget, |s| {
                s.aborted || s.work.spent >= s.work.limit
            })
    }

    fn skip(&mut self, past: bool) {
        if self.sample.is_some() {
            self.sample_skip(past);
            return;
        }
        while self.left > 0 && (past || !self.at_budget()) {
            if self.unranked(self.order[self.at]) {
                return;
            }
            if let Some(frontier) = &mut self.frontier {
                if !frontier.work.charge(1) {
                    frontier.work.spent = frontier.work.limit;
                    return;
                }
            }
            self.at += 1;
            self.walked += 1;
        }
    }

    fn sample_skip(&mut self, past: bool) {
        while !self.exhausted() && (past || !self.at_budget()) {
            if self.unranked(self.order[self.at]) {
                return;
            }
            let sample = self.sample.as_mut().unwrap();
            if !sample.work.charge(1) {
                sample.aborted = true;
                return;
            }
            self.at += 1;
            self.walked += 1;
        }
    }

    /// The next `size` unranked matches, within P_s unless `past`.
    fn take(&mut self, size: usize, past: bool) -> tantivy::Result<Vec<DocId>> {
        if self.sample.is_some() {
            return self.sample_take(size);
        }
        let mut docs = Vec::new();
        while docs.len() < size && self.left > 0 && (past || !self.at_budget()) {
            let doc = self.order[self.at];
            let matched = self.unranked(doc);
            if let Some(frontier) = &mut self.frontier {
                let opens = if matched && docs.is_empty() && self.ranker.is_none() {
                    frontier.opens * SEEK_UNITS
                } else {
                    0
                };
                let units = 1 + u64::from(matched) * frontier.cost + opens;
                if !frontier.work.charge(units) {
                    frontier.work.spent = frontier.work.limit;
                    break;
                }
            }
            self.at += 1;
            self.walked += 1;
            if matched {
                docs.push(doc);
                self.left -= 1;
                self.ranked_here += 1;
            }
        }
        Ok(docs)
    }

    fn sample_take(&mut self, size: usize) -> tantivy::Result<Vec<DocId>> {
        let mut candidates = Vec::new();
        while candidates.len() < size && !self.exhausted() && !self.at_budget() {
            let doc = self.order[self.at];
            if !self.sample.as_mut().unwrap().work.charge(1) {
                self.sample.as_mut().unwrap().aborted = true;
                break;
            }
            self.at += 1;
            self.walked += 1;
            if self.unranked(doc) {
                candidates.push((doc, (self.at - 1) as u32));
            }
        }
        candidates.sort_unstable_by_key(|&(doc, _)| doc);
        let sample = self.sample.as_mut().unwrap();
        let mut probe = sample.members.round();
        let mut docs = Vec::new();
        for (index, &(doc, priority)) in candidates.iter().enumerate() {
            if sample.coverage.contains(doc) {
                docs.push((doc, priority));
                continue;
            }
            match probe.matches(doc, &mut sample.work)? {
                Some(true) => docs.push((doc, priority)),
                Some(false) => {}
                None => {
                    sample.aborted = true;
                    // Probing is in doc order, not static priority. The
                    // earliest untested candidate may be later in this slice.
                    let first = candidates[index..].iter().map(|(_, at)| *at).min().unwrap();
                    self.at = self.at.min(first as usize);
                    break;
                }
            }
        }
        // Membership seeks need doc order. Budget trimming must retain the
        // static-order priority in which the walk selected these records.
        docs.sort_unstable_by_key(|&(_, priority)| priority);
        Ok(docs.into_iter().map(|(doc, _)| doc).collect())
    }

    /// A successful charge can fill the allowance without setting the
    /// explicit abort flag. An untested remainder is still an abort.
    fn sample_aborted(&self) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|sample| sample.aborted || (self.at_budget() && !self.exhausted()))
    }

    /// An aborted batch is safe only when neither the untested suffix nor
    /// a known match dropped by the key budget can improve the retained page.
    fn aborted_page_is_unproved(&self, worst: Option<&GlobalRankKey>) -> bool {
        let Some(sample) = self.sample.as_ref().filter(|_| self.sample_aborted()) else {
            return false;
        };
        worst.is_none_or(|worst| {
            !self.beaten_by(worst)
                || sample
                    .unranked_doc
                    .is_some_and(|doc| self.keys.floor_key(doc, self.floor) >= *worst)
        })
    }

    /// A full page beats both the untouched suffix and any known match
    /// dropped by this segment's key budget. Such a segment needs no work.
    fn cannot_improve(&self, held: &Held, window: usize) -> bool {
        held.peek()
            .filter(|_| held.len() >= window)
            .is_some_and(|Reverse((worst, _))| {
                self.beaten_by(worst) && !self.aborted_page_is_unproved(Some(worst))
            })
    }

    /// No match left here can beat `worst`: the floor at the next position
    /// (every later record is no better by its static parts) loses to it.
    fn beaten_by(&self, worst: &GlobalRankKey) -> bool {
        self.exhausted() || self.keys.floor_key(self.order[self.at], self.floor) < *worst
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

/// A segment's startup allowance, independent of proportional work.
fn startup_allowances(
    computer: &FastRankingComputer,
    readers: &[SegmentReader],
    costs: &[(u64, u64)],
    members: Option<&[Membership]>,
    maximum: usize,
) -> Vec<u64> {
    match members {
        Some(members) => readers
            .iter()
            .zip(costs)
            .zip(members)
            .map(|((reader, (cost, opens)), member)| {
                let docs = maximum.min(reader.max_doc() as usize) as u64;
                let rounds = u64::from(u64::BITS - (docs / FIRST_ROUND as u64 + 1).leading_zeros());
                computer.static_columns(reader) * SEEK_UNITS
                    + rounds * opens * SEEK_UNITS
                    + docs * (cost + member.probe_work() + 1)
            })
            .collect(),
        None => vec![0; readers.len()],
    }
}

/// Reserve counted-page fill and each segment's startup within the work cap.
fn walk_allowances(
    computer: &FastRankingComputer,
    readers: &[SegmentReader],
    costs: &[(u64, u64)],
    members: Option<&[Membership]>,
    window: usize,
    needs_page: bool,
    share: u64,
) -> Option<(Vec<u64>, u64)> {
    let Some(members) = members else {
        return Some((vec![0; readers.len()], share));
    };
    // Include the bitmap walk/copy and per-segment rank opens for page fill.
    let reserve = if needs_page {
        let key = costs.iter().map(|c| c.0).max().unwrap_or(0);
        let opens: u64 = costs.iter().map(|c| c.1 * SEEK_UNITS).sum();
        window as u64 * key
            + opens
            + readers
                .iter()
                .map(|r| u64::from(r.max_doc()).div_ceil(64))
                .sum::<u64>()
    } else {
        0
    };
    if reserve > share {
        CollectorFallback::ReserveOverShare.record();
        tracing::debug!(
            reason = CollectorFallback::ReserveOverShare.as_str(),
            reserve,
            share,
            "static walk keeps the existing page collector"
        );
        return None;
    }
    let share = share - reserve;
    // Pay opens and a retained window per segment before dividing by size.
    let mut starts = startup_allowances(computer, readers, costs, Some(members), window);
    let mut startup: u64 = starts.iter().sum();
    if startup > share {
        // Wide prefix lists may not fund a second whole page per segment.
        // Keep the global page reserve and fund each segment's first probe.
        starts = startup_allowances(computer, readers, costs, Some(members), 1);
        tracing::debug!(
            full_window_startup = startup,
            first_probe_startup = starts.iter().sum::<u64>(),
            share,
            "sample walk uses a first-probe startup reservation"
        );
        startup = starts.iter().sum();
    }
    if startup > share {
        CollectorFallback::StartupOverShare.record();
        tracing::debug!(
            reason = CollectorFallback::StartupOverShare.as_str(),
            startup,
            share,
            "static walk keeps the existing page collector"
        );
        // Keep the estimate/flags, but let the existing collector fill the page.
        return None;
    }
    Some((starts, share - startup))
}

#[cfg(test)]
fn note_sample_work(walks: &[Walk<'_>], top_spent: u64, rank_top: bool, total: u64) {
    let ranked_top = if rank_top {
        total - walks.iter().map(|w| w.left).sum::<u64>()
    } else {
        0
    };
    let mut report = [top_spent, 0, ranked_top];
    for walk in walks {
        let b = &walk.sample.as_ref().unwrap().work;
        report[0] += b.spent;
        report[1] += b.columns;
        report[2] += b.ranked;
    }
    super::count_rank::SAMPLE_WORK.with(|x| x.set(report));
}

#[cfg(test)]
fn apply_sample_limit(walks: &mut [Walk<'_>]) {
    SAMPLE_LIMIT.with(|limit| {
        if let Some((records, units)) = limit.get() {
            for walk in walks {
                if walk.reader.max_doc() == records {
                    let sample = walk.sample.as_mut().expect("sampled test walk");
                    let limit = sample.work.spent + units;
                    assert!(
                        limit <= sample.work.limit,
                        "test must not raise the work cap"
                    );
                    sample.work.limit = limit;
                    assert!(
                        sample.work.charge(units),
                        "the exact startup charge succeeds"
                    );
                }
            }
        }
    });
}

#[cfg(test)]
fn note_walks(walks: &[Walk<'_>], full_page: bool) {
    WALKED.with(|walked| {
        *walked.borrow_mut() = walks
            .iter()
            .map(|w| Walked {
                walked: w.walked,
                budget: w.budget,
                ranked: w.ranked_here,
                top: w.ranked.as_ref().map_or(0, |top| top.len() as u64),
                aborted: w.sample_aborted(),
                explicit_aborted: w.sample.as_ref().is_some_and(|sample| sample.aborted),
                sample_work: w
                    .sample
                    .as_ref()
                    .map(|sample| (sample.work.spent, sample.work.limit)),
                max_doc: w.reader.max_doc(),
                full_page,
            })
            .collect();
    });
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
        self.walk_counted(searcher, window, counted, None, work)
    }

    pub(super) fn sample_then_walk(
        &self,
        searcher: &Searcher,
        window: usize,
        counted: Counted,
        members: Vec<Membership>,
        work: u64,
    ) -> tantivy::Result<Option<Vec<(GlobalRankKey, DocAddress)>>> {
        self.walk_counted(searcher, window, counted, Some(members), work)
    }

    fn walk_counted(
        &self,
        searcher: &Searcher,
        window: usize,
        counted: Counted,
        members: Option<Vec<Membership>>,
        work: u64,
    ) -> tantivy::Result<Option<Vec<(GlobalRankKey, DocAddress)>>> {
        if !self.computer.walks() {
            CollectorFallback::UnsupportedWalk.record();
            return Ok(None);
        }
        let Counted {
            matches,
            tops,
            costs,
            coverage,
            tag_keys,
            floors,
            ..
        } = counted;
        let sampled = members.is_some();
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
            orders.push(if *left == 0 && !sampled {
                Some(Arc::default())
            } else {
                self.computer.cached_static_order(reader)?
            });
        }
        let Some(orders) = orders.into_iter().collect::<Option<Vec<Arc<Vec<DocId>>>>>() else {
            CollectorFallback::StaticOrderUnready.record();
            tracing::debug!(
                reason = CollectorFallback::StaticOrderUnready.as_str(),
                "static walk keeps the existing page collector"
            );
            return Ok(None);
        };
        let probe = |reader: &SegmentReader| {
            Probe::open(
                &self.states,
                reader,
                Arc::clone(&self.count),
                self.computer.tag_proximity(),
            )
            .map(Some)
        };
        let mut held = Held::new();
        if rank_top {
            for hit in self
                .computer
                .rank_counted(searcher, window, tops.clone(), probe)?
            {
                offer(&mut held, window, hit);
            }
        }
        let top_spent = if rank_top { top_work } else { 0 };
        let share = work - top_spent;
        let Some((starts, share)) = walk_allowances(
            &self.computer,
            readers,
            &costs,
            members.as_deref(),
            window,
            held.len() < window,
            share,
        ) else {
            return Ok(None);
        };
        let all: u64 = readers
            .iter()
            .map(|r| u64::from(r.max_doc()))
            .sum::<u64>()
            .max(1);
        let total: u64 = matches.iter().map(|m| m.len() as u64).sum();
        // A sparse completed membership can have a long cheap static prefix.
        // Fund a complete bitmap walk and a full page on every segment before
        // selecting actual charged work instead of a density-derived ceiling.
        let frontier = !sampled
            && readers.len() > 1
            && readers
                .iter()
                .zip(&matches)
                .any(|(r, m)| m.len() < r.num_docs() as usize)
            && readers.iter().zip(&costs).all(|(r, (cost, opens))| {
                let allocated = share * u64::from(r.max_doc()).max(1) / all;
                u64::from(r.max_doc())
                    + window.max(FIRST_ROUND) as u64 * cost
                    + (opens + self.computer.static_columns(r)) * SEEK_UNITS
                    <= allocated
            });
        let mut walks = Vec::with_capacity(readers.len());
        let members: Vec<_> = members.map_or_else(
            || (0..readers.len()).map(|_| None).collect(),
            |members| members.into_iter().map(Some).collect(),
        );
        let coverage: Vec<_> = coverage.map_or_else(
            || (0..readers.len()).map(|_| None).collect(),
            |coverage| coverage.into_iter().map(Some).collect(),
        );
        let mut samples = members.into_iter().zip(coverage);
        let segments = readers.iter().zip(matches).zip(tops).zip(lefts).zip(orders);
        for (ordinal, ((((reader, matches), top), left), order)) in segments.enumerate() {
            let max_doc = u64::from(reader.max_doc()).max(1);
            // The floor keys' ranker opens the static columns once.
            let columns = self.computer.static_columns(reader);
            let allocated = starts[ordinal] + share * max_doc / all;
            let share = allocated.saturating_sub(columns * SEEK_UNITS);
            let (members, coverage) = samples.next().unwrap();
            let sample = members.zip(coverage).map(|(members, coverage)| Sample {
                coverage,
                members,
                cost: costs[ordinal].0,
                opens: costs[ordinal].1,
                work: Budget {
                    limit: allocated,
                    spent: columns * SEEK_UNITS,
                    ..Default::default()
                },
                aborted: false,
                unranked_doc: None,
            });
            let ranked = if rank_top {
                Some(top)
            } else if sampled {
                Some(BitSet::with_max_value(reader.max_doc().max(1)))
            } else {
                None
            };
            walks.push(Walk {
                reader,
                ordinal: ordinal as u32,
                order,
                budget: if frontier {
                    allocated
                } else {
                    budget(share, max_doc, left, costs[ordinal])
                },
                ranked,
                seen: None,
                matches,
                at: 0,
                walked: 0,
                left,
                ranked_here: 0,
                floor: match &floors {
                    Some(f) => f[ordinal],
                    None => self.floor(reader)?,
                },
                keys: self.computer.ranker(reader, None)?,
                ranker: None,
                tag_keys,
                local: BinaryHeap::new(),
                sample,
                frontier: frontier.then_some(Frontier {
                    work: Budget {
                        limit: allocated,
                        spent: columns * SEEK_UNITS,
                        ..Default::default()
                    },
                    cost: costs[ordinal].0,
                    opens: costs[ordinal].1,
                }),
            });
        }
        #[cfg(test)]
        apply_sample_limit(&mut walks);
        if frontier && !rank_top && self.computer.pair_candidates_first() {
            self.seed_text_candidates(&mut walks, &mut held, window)?;
        }
        let walked = if frontier {
            self.frontier_rounds(&mut walks, &mut held, window, rank_top)?
        } else {
            self.walk_rounds(&mut walks, &mut held, window, rank_top)?
        };
        let Some((stop, rounds)) = walked else {
            return Ok(None);
        };
        let need = window.min(total as usize);
        self.fill_page(&mut walks, &mut held, window, need, sampled)?;
        #[cfg(test)]
        if sampled {
            note_sample_work(&walks, top_spent, rank_top, total);
        }
        self.computer.check_errors()?;
        #[cfg(test)]
        note_walks(&walks, held.len() >= window);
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

    /// Keep the page full using the charged global reserve for sampled
    /// queries, or the remaining exact matches after a complete count.
    fn fill_page(
        &self,
        walks: &mut [Walk<'_>],
        held: &mut Held,
        window: usize,
        need: usize,
        sampled: bool,
    ) -> tantivy::Result<()> {
        if sampled {
            for walk in walks.iter_mut() {
                if held.len() >= need {
                    break;
                }
                let saved = walk.sample.as_ref().unwrap().work.limit;
                // The global reserve pays this bounded known-match fill.
                walk.sample.as_mut().unwrap().work.limit = u64::MAX;
                walk.sample
                    .as_mut()
                    .unwrap()
                    .work
                    .charge(u64::from(walk.reader.max_doc()).div_ceil(64));
                let mut counted = BitSetDocSet::from(walk.matches.clone());
                let mut docs = Vec::new();
                while counted.doc() != TERMINATED && docs.len() < need - held.len() {
                    let doc = counted.doc();
                    if !walk.ranked.as_ref().unwrap().contains(doc) {
                        docs.push(doc);
                    }
                    counted.advance();
                }
                self.rank(walk, docs, held, window)?;
                walk.sample.as_mut().unwrap().work.limit = saved;
            }
        } else {
            while held.len() < need && walks.iter().any(|walk| !walk.exhausted()) {
                for walk in walks.iter_mut() {
                    walk.skip(true);
                    let docs = walk.take(need - held.len(), true)?;
                    self.rank(walk, docs, held, window)?;
                }
            }
        }
        Ok(())
    }

    fn seed_text_candidates(
        &self,
        walks: &mut [Walk<'_>],
        held: &mut Held,
        window: usize,
    ) -> tantivy::Result<()> {
        let mut sources = Vec::with_capacity(walks.len());
        for walk in walks.iter_mut() {
            sources.push(None);
            if walk.left < window as u64 {
                continue;
            }
            let frontier = walk.frontier.as_mut().expect("completed frontier");
            let reserve = u64::from(walk.reader.max_doc()) + window as u64 * frontier.cost;
            let open = frontier.opens * SEEK_UNITS;
            let limit = frontier
                .work
                .limit
                .saturating_sub(frontier.work.spent + reserve + open);
            if limit == 0 {
                continue;
            }
            assert!(frontier.work.charge(open));
            let mut probe = Probe::open(&self.states, walk.reader, Arc::clone(&self.count), true)?;
            let mut work = Budget {
                limit,
                ..Default::default()
            };
            let candidates = probe.candidates(&walk.matches, &mut work);
            assert!(frontier.work.charge(work.spent));
            walk.ranker = Some(self.computer.ranker(walk.reader, Some(probe))?);
            #[cfg(test)]
            RANKER_OPENS.with(|n| n.set(n.get() + 1));
            tracing::debug!(
                spent = work.spent,
                limit,
                kept = candidates.as_ref().map(|m| m.len()),
                total = walk.matches.len(),
                "co-located text candidates"
            );
            *sources.last_mut().unwrap() =
                candidates.filter(|m| m.len() > 0 && m.len() < walk.matches.len());
        }
        // Seeding walks a bitmap a second time. First guarantee that the
        // priority phase fills the page, so a budget stop never needs an
        // unfunded second bitmap scan in fill_page.
        if sources.iter().flatten().map(BitSet::len).sum::<usize>() < window {
            return Ok(());
        }
        for (walk, candidates) in walks.iter_mut().zip(sources) {
            let Some(candidates) = candidates else {
                continue;
            };
            let count = candidates.len();
            let all = std::mem::replace(&mut walk.matches, candidates);
            let left = walk.left;
            walk.left = walk.matches.len() as u64;
            walk.seen = Some(BitSet::with_max_value(walk.reader.max_doc().max(1)));
            let docs = walk.take(count, false)?;
            walk.matches = all;
            walk.left = left - docs.len() as u64;
            walk.at = 0;
            // Restore complete membership before release_finished checks it.
            self.rank(walk, docs, held, window)?;
        }
        Ok(())
    }

    /// Pick the greatest still-possible full key across segment frontiers.
    /// All text bounds and mutants are the original walk's; rankers survive
    /// batches, and every skipped bitmap bit and ranked key pays its share.
    fn frontier_rounds(
        &self,
        walks: &mut [Walk<'_>],
        held: &mut Held,
        window: usize,
        rank_top: bool,
    ) -> tantivy::Result<Option<(Stop, u64)>> {
        let mut rounds = 0;
        let mut sizes = vec![FIRST_ROUND; walks.len()];
        // Pair-priority pages can prove early; doubling their batches ranks
        // past that proof. Longer queries amortize their position rewinds.
        let double_batches = !self.computer.pair_candidates_first();
        let mut frontiers = BinaryHeap::new();
        let mut blocked: Option<GlobalRankKey> = None;
        let beaten = |bound: &GlobalRankKey, held: &Held| {
            held.peek()
                .filter(|_| held.len() >= window)
                .is_some_and(|Reverse((worst, _))| bound < worst)
        };
        for (i, walk) in walks.iter_mut().enumerate() {
            walk.skip(false);
            if !walk.exhausted() {
                let bound = walk.keys.floor_key(walk.order[walk.at], walk.floor);
                if beaten(&bound, held) {
                    walk.ranker = None;
                } else if walk.at_budget() {
                    blocked = Some(blocked.map_or(bound.clone(), |b| b.max(bound)));
                } else {
                    frontiers.push((bound, i));
                }
            }
        }
        loop {
            let next = frontiers
                .peek()
                .map(|(bound, _)| bound)
                .into_iter()
                .chain(blocked.as_ref())
                .max();
            let proved = next.is_none()
                || held
                    .peek()
                    .filter(|_| held.len() >= window)
                    .is_some_and(|Reverse((worst, _))| next.is_some_and(|bound| bound < worst));
            if proved {
                return Ok(Some((
                    if rounds == 0 && rank_top {
                        Stop::Top
                    } else {
                        Stop::Proved
                    },
                    rounds,
                )));
            }
            // Only blocked, already-spent segments can still improve a full
            // page. Do not reopen rankers for active frontiers it already beats.
            if held
                .peek()
                .filter(|_| held.len() >= window)
                .is_some_and(|Reverse((worst, _))| {
                    frontiers.peek().is_some_and(|(bound, _)| bound < worst)
                })
            {
                return Ok(Some((Stop::Budget, rounds)));
            }
            let Some((_, i)) = frontiers.pop() else {
                return Ok(Some((Stop::Budget, rounds)));
            };
            let docs = walks[i].take(sizes[i], false)?;
            if double_batches {
                sizes[i] = sizes[i].saturating_mul(2);
            }
            self.rank(&mut walks[i], docs, held, window)?;
            rounds += 1;
            let walk = &mut walks[i];
            walk.skip(false);
            if !walk.exhausted() {
                let bound = walk.keys.floor_key(walk.order[walk.at], walk.floor);
                if beaten(&bound, held) {
                    walk.ranker = None;
                } else if walk.at_budget() {
                    blocked = Some(blocked.map_or(bound.clone(), |b| b.max(bound)));
                } else {
                    frontiers.push((bound, i));
                }
            }
        }
    }

    /// Run each active segment independently until the page is proved or
    /// every segment has exhausted its order or allowance.
    fn walk_rounds(
        &self,
        walks: &mut [Walk<'_>],
        held: &mut Held,
        window: usize,
        rank_top: bool,
    ) -> tantivy::Result<Option<(Stop, u64)>> {
        let (mut size, mut rounds) = (FIRST_ROUND, 0u64);
        let stop = loop {
            if self.proved(walks, held, window) {
                break if rounds == 0 && rank_top {
                    Stop::Top
                } else {
                    Stop::Proved
                };
            }
            if walks.iter().all(|walk| {
                walk.exhausted() || walk.at_budget() || walk.cannot_improve(held, window)
            }) {
                break Stop::Budget;
            }
            for walk in walks.iter_mut() {
                if walk.cannot_improve(held, window) {
                    continue;
                }
                let docs = walk.take(size, false)?;
                self.rank(walk, docs, held, window)?;
            }
            rounds += 1;
            size *= 2;
        };
        #[cfg(test)]
        note_walks(walks, held.len() >= window);
        let worst = held
            .peek()
            .filter(|_| held.len() >= window)
            .map(|Reverse((key, _))| key);
        if walks
            .iter()
            .any(|walk| walk.aborted_page_is_unproved(worst))
        {
            CollectorFallback::AbortedSegmentUnproved.record();
            tracing::debug!(
                reason = CollectorFallback::AbortedSegmentUnproved.as_str(),
                "static walk keeps the existing page collector"
            );
            return Ok(None);
        }
        Ok(Some((stop, rounds)))
    }

    /// Every match is ranked, or the page is full and no segment can beat
    /// its worst key.
    fn proved(&self, walks: &mut [Walk<'_>], held: &Held, window: usize) -> bool {
        for walk in walks.iter_mut() {
            walk.skip(false);
            walk.release_finished(held, window);
        }
        let worst = held
            .peek()
            .filter(|_| held.len() >= window)
            .map(|Reverse((worst, _))| worst);
        // Aborting does not veto a proof when the rewound remainder and
        // any key-budget-dropped match already lose to the retained page.
        if walks
            .iter()
            .any(|walk| walk.aborted_page_is_unproved(worst))
        {
            return false;
        }
        if walks.iter().all(|walk| walk.exhausted()) {
            return true;
        }
        let Some(worst) = worst else {
            return window == 0;
        };
        walks.iter().all(|walk| walk.beaten_by(worst))
    }

    /// Ranks the records in rising order, with a probe opened for them.
    fn rank(
        &self,
        walk: &mut Walk<'_>,
        mut docs: Vec<DocId>,
        held: &mut Held,
        window: usize,
    ) -> tantivy::Result<()> {
        if docs.is_empty() {
            walk.release_finished(held, window);
            return Ok(());
        }
        if let Some(sample) = &mut walk.sample {
            // Retained lists are already open. A later reopen pays again.
            let open = if walk.ranker.is_none() {
                sample.opens * SEEK_UNITS
            } else {
                0
            };
            let can = sample
                .work
                .limit
                .saturating_sub(sample.work.spent)
                .saturating_sub(open)
                / sample.cost;
            let keep = docs.len().min(can as usize);
            if keep < docs.len() {
                sample.aborted = true;
                sample.unranked_doc = Some(docs[keep]);
                docs.truncate(keep);
            }
            if docs.is_empty() {
                walk.release_finished(held, window);
                return Ok(());
            }
            #[cfg(test)]
            OPEN_CHARGES.with(|v| v.set(v.get() + u64::from(open > 0)));
            sample.work.charge(open + docs.len() as u64 * sample.cost);
            sample.work.ranked += docs.len() as u64;
            walk.ranked_here += docs.len() as u64;
        }
        docs.sort_unstable();
        if walk.ranker.is_none() {
            walk.ranker = Some(if walk.tag_keys {
                self.computer.tag_ranker(walk.reader)?
            } else {
                let probe = Probe::open(
                    &self.states,
                    walk.reader,
                    Arc::clone(&self.count),
                    self.computer.tag_proximity(),
                )?;
                self.computer.ranker(walk.reader, Some(probe))?
            });
            #[cfg(test)]
            RANKER_OPENS.with(|n| n.set(n.get() + 1));
        }
        let ranker = walk.ranker.as_mut().expect("opened above");
        for doc in docs {
            #[cfg(test)]
            let decode_all = super::fast::ALL_KEYS.with(std::cell::Cell::get);
            #[cfg(not(test))]
            let decode_all = false;
            let worst = if walk.local.len() >= window && !decode_all {
                walk.local.peek().map(|Reverse(key)| key)
            } else {
                None
            };
            if let Some(local) = ranker.competitive_local_key(doc, worst, walk.floor.proximity)? {
                let competes = walk.local.len() < window
                    || walk
                        .local
                        .peek()
                        .is_some_and(|Reverse(worst)| local > *worst);
                if competes {
                    walk.local.push(Reverse(local.clone()));
                    if walk.local.len() > window {
                        walk.local.pop();
                    }
                }
                // Every global winner is among its segment's best `window`.
                // Do not decode dictionaries for candidates it already beats.
                if competes || decode_all {
                    offer(
                        held,
                        window,
                        (ranker.global_key(local), DocAddress::new(walk.ordinal, doc)),
                    );
                }
            }
            if walk.sample.is_some() {
                walk.ranked
                    .as_mut()
                    .expect("sample tracks ranked records")
                    .insert(doc);
            }
            if let Some(seen) = &mut walk.seen {
                seen.insert(doc);
            }
        }
        walk.release_finished(held, window);
        Ok(())
    }

    /// The segment's text floor: the best typo tier and attribute its lists
    /// name (`text_floor`), exact at 0 unless no typo-0 match can be exact,
    /// and proximity at `minProximity` per
    /// neighbouring pair of words with position lists on a common path, 100
    /// for any other pair, as `TagPositions` sums them.
    pub(super) fn floor(&self, reader: &SegmentReader) -> tantivy::Result<TextFloor> {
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
