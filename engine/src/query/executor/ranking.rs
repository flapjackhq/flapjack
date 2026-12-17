use super::distinct::{group_count, DistinctGroups};
use super::facet_collector::{PreparedFacetCollector, PreparedFacetCounts};
use super::metrics::{CollectorFallback, QueryPhase};
use super::QueryExecutor;
use crate::error::Result;
use crate::index::manager::{
    ranking_route, FastRankingComputer, GlobalRankingCollector, GlobalRankingPlan,
    RankingCollectionMode, Route, RouteRequest,
};
use crate::types::ScoredDocument;
use std::sync::Arc;
use tantivy::collector::Count;
use tantivy::query::{AllQuery, BooleanQuery, EnableScoring, Occur, Query};
use tantivy::Searcher;
use tantivy::{DocAddress, DocSet};

impl QueryExecutor {
    pub(crate) fn with_global_ranking(mut self, plan: Option<Arc<GlobalRankingPlan>>) -> Self {
        self.global_ranking = plan;
        self
    }

    pub(crate) fn with_tagged(
        mut self,
        tagged: Option<Arc<crate::index::manager::tagged_route::Routed>>,
    ) -> Self {
        self.tagged = tagged;
        self
    }

    pub(crate) fn ranking_plan(&self) -> Option<Arc<GlobalRankingPlan>> {
        self.global_ranking.clone().or_else(|| {
            GlobalRankingPlan::enabled(self.settings.as_deref()).then(|| {
                Arc::new(GlobalRankingPlan::basic(
                    &self.query_text,
                    &self.searchable_paths,
                    self.settings.as_deref(),
                ))
            })
        })
    }

    fn rank_exact_facets(
        &self,
        searcher: &Searcher,
        query: &dyn Query,
        computer: &FastRankingComputer,
        window: usize,
        facets: PreparedFacetCollector,
        groups: Option<&Arc<DistinctGroups>>,
    ) -> Result<(usize, RankedPage, PreparedFacetCounts, Option<usize>)> {
        let routed = self.tagged.as_ref().filter(|_| groups.is_none());
        let floors = routed
            .map(|r| r.facet_floors(searcher))
            .transpose()?
            .flatten();
        let Some(floors) = floors else {
            return self.search_bounded(
                searcher,
                query,
                &(
                    Count,
                    computer.collector(window).grouped(groups.cloned()),
                    facets,
                    group_count(groups, searcher),
                ),
            );
        };
        let (records, counts, matches) = if let Some(bitmaps) = facets.memberships(searcher)? {
            // One query-local filtered membership drives both exact facet
            // intersections and the page; do not rescan filters per value.
            let (records, matches) = self.search_bounded(searcher, query, &(Count, MatchBits))?;
            let counts = bitmaps.count(&matches);
            (records, counts, matches)
        } else {
            self.search_bounded(searcher, query, &(Count, facets, MatchBits))?
        };
        let (selected, matches) = routed
            .unwrap()
            .facet_window(searcher, window, matches, floors)?;
        let selected = match selected {
            Some(page) => page,
            None => {
                let page = computer.rank_counted(searcher, window, matches, |_| Ok(None))?;
                routed.unwrap().count.exact_page();
                page
            }
        };
        Ok((records, selected, counts, None))
    }

    pub(crate) fn execute_global_ranking(
        &self,
        searcher: &Searcher,
        query: Box<dyn Query>,
        plan: Arc<GlobalRankingPlan>,
        (limit, offset): (usize, usize),
        facets: Option<PreparedFacetCollector>,
        groups: Option<&Arc<DistinctGroups>>,
    ) -> Result<(Vec<ScoredDocument>, usize, PreparedFacetCounts)> {
        let start = std::time::Instant::now();
        #[cfg(test)]
        let start_all = start;
        let window = limit.saturating_add(offset);
        let geo = super::geo::selections(query.as_ref());
        let mut route = ranking_route(
            &plan,
            RouteRequest {
                window,
                facets: facets.is_some(),
                all_matches: is_all_matches(query.as_ref()),
                grouped: groups.is_some(),
            },
        );
        if !matches!(route, Route::Collector(_)) {
            let prepared = match &self.tagged {
                // Prepared over the same plan by the one-word route.
                Some(routed) => Ok(routed.computer.clone()),
                None => FastRankingComputer::prepare(
                    Arc::clone(&plan),
                    searcher,
                    &self.converter,
                    &self.tantivy_schema,
                    geo,
                )?,
            };
            match prepared {
                Err(reason) => route = Route::Collector(reason),
                Ok(computer) => {
                    self.set_ranking_route(route);
                    let collector = computer.collector(window).grouped(groups.cloned());
                    let counted = group_count(groups, searcher);
                    let (records, selected, facets, grouped) = if route == Route::Static {
                        (
                            searcher.num_docs() as usize,
                            computer.all_matches(searcher, window)?,
                            PreparedFacetCounts::default(),
                            None,
                        )
                    } else if let Some(facets) = facets {
                        CollectorFallback::FacetBypass.record();
                        self.rank_exact_facets(
                            searcher,
                            query.as_ref(),
                            &computer,
                            window,
                            facets,
                            groups,
                        )?
                    } else if let Some((records, selected)) = self
                        .tagged
                        .as_ref()
                        .filter(|_| groups.is_none())
                        .map(|routed| routed.count_then_rank(searcher, query.as_ref(), window))
                        .transpose()?
                        .flatten()
                    {
                        // Counted, then every match ranked (`count_rank`).
                        (records, selected, PreparedFacetCounts::default(), None)
                    } else {
                        if self.tagged.is_none() {
                            CollectorFallback::NotTagged.record();
                        } else if groups.is_some() {
                            CollectorFallback::DistinctBypass.record();
                        }
                        let (records, selected, grouped) = self.search_bounded(
                            searcher,
                            query.as_ref(),
                            &(Count, collector, counted),
                        )?;
                        (records, selected, PreparedFacetCounts::default(), grouped)
                    };
                    let records = self
                        .tagged
                        .as_ref()
                        .and_then(|r| r.count.estimated_total())
                        .unwrap_or(records);
                    computer.check_errors()?;
                    self.observe_phase(QueryPhase::Collect, start);
                    self.set_matched_docs(records);
                    self.set_candidates_collected(records);
                    let total = grouped.unwrap_or(records);
                    let start = std::time::Instant::now();
                    let addresses: Vec<DocAddress> = selected
                        .into_iter()
                        .skip(offset)
                        .take(limit)
                        .map(|(_, address)| address)
                        .collect();
                    // D4: a routed answer's score is 0.0. Callers that read the
                    // score (R12, R13, R26) keep today's path.
                    let scored = if self.tagged.is_some() {
                        addresses
                            .into_iter()
                            .map(|address| (0.0, address))
                            .collect()
                    } else {
                        score_retained(searcher, query.as_ref(), addresses)?
                    };
                    self.observe_phase(QueryPhase::Rank, start);
                    let start = std::time::Instant::now();
                    let documents = self.reconstruct_documents(searcher, scored)?;
                    self.observe_phase(QueryPhase::Fetch, start);
                    #[cfg(test)]
                    if let Some(routed) = &self.tagged {
                        routed.note_page(&documents, total);
                    }
                    #[cfg(test)]
                    crate::index::manager::tagged_route::note_time("execution", start_all);
                    return Ok((documents, total, facets));
                }
            }
        }
        self.set_ranking_route(route);
        let make = |mode| {
            GlobalRankingCollector::new(
                Arc::clone(&plan),
                Arc::clone(&self.converter),
                self.tantivy_schema.clone(),
                mode,
            )
            .with_geo_selections(super::geo::selections(query.as_ref()))
        };
        // Relevant sorting needs the maximum over every match, not a retained window.
        // These two scalar passes use constant memory and are only needed at 1..99.
        let (average, threshold) = if let Some(strictness) = plan.score_threshold_fraction() {
            let stats = self.search_bounded(
                searcher,
                query.as_ref(),
                &make(RankingCollectionMode::Lengths),
            )?;
            let average = stats.length_sum as f32 / stats.count.max(1) as f32;
            let maximum = self
                .search_bounded(
                    searcher,
                    query.as_ref(),
                    &make(RankingCollectionMode::Maximum { average }),
                )?
                .maximum;
            (average, Some(strictness * maximum))
        } else {
            (0.0, None)
        };
        let collector = make(RankingCollectionMode::Top {
            window: limit.saturating_add(offset),
            average,
            threshold,
        })
        .grouped(groups.cloned());
        let counted = group_count(groups, searcher);
        let (records, selection, facets, grouped) = if let Some(facets) = facets {
            CollectorFallback::FacetBypass.record();
            self.search_bounded(
                searcher,
                query.as_ref(),
                &(Count, collector, facets, counted),
            )?
        } else {
            let (records, selection, grouped) =
                self.search_bounded(searcher, query.as_ref(), &(Count, collector, counted))?;
            (records, selection, PreparedFacetCounts::default(), grouped)
        };
        self.observe_phase(QueryPhase::Collect, start);
        self.set_matched_docs(records);
        self.set_candidates_collected(records);
        let total = grouped.unwrap_or(records);
        let start = std::time::Instant::now();
        let documents = selection
            .documents
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();
        self.observe_phase(QueryPhase::Rank, start);
        self.observe_phase(QueryPhase::Fetch, std::time::Instant::now());
        #[cfg(test)]
        crate::index::manager::tagged_route::note_time("execution", start_all);
        Ok((documents, total, facets))
    }
}

// A wrapper around AllQuery is common even without filters. Never bypass an
// exclusion or any other clause when using the index's complete static order.
pub(super) fn is_all_matches(query: &dyn Query) -> bool {
    if query.is::<AllQuery>() {
        return true;
    }
    query.downcast_ref::<BooleanQuery>().is_some_and(|boolean| {
        let clauses = boolean.clauses();
        clauses.len() == 1
            && clauses[0].0 != Occur::MustNot
            && boolean.get_minimum_number_should_match()
                <= usize::from(clauses[0].0 == Occur::Should)
            && is_all_matches(clauses[0].1.as_ref())
    })
}

// Ranking at strictness 100 does not use BM25. Preserve response scores by
// evaluating it only for retained hits, rather than for every matching record.
fn score_retained(
    searcher: &Searcher,
    query: &dyn Query,
    addresses: Vec<DocAddress>,
) -> Result<Vec<(f32, DocAddress)>> {
    let weight = query.weight(EnableScoring::enabled_from_searcher(searcher))?;
    let mut order: Vec<_> = addresses.iter().copied().enumerate().collect();
    order.sort_unstable_by_key(|(_, address)| (address.segment_ord, address.doc_id));
    let mut scores = vec![0.0; addresses.len()];
    let mut current = None;
    let mut scorer = None;
    for (position, address) in order {
        if current != Some(address.segment_ord) {
            scorer = Some(weight.scorer(searcher.segment_reader(address.segment_ord), 1.0)?);
            current = Some(address.segment_ord);
        }
        let scorer = scorer.as_mut().unwrap();
        if scorer.seek(address.doc_id) != address.doc_id {
            return Err(crate::error::FlapjackError::Tantivy(
                "retained ranking document does not match query snapshot".into(),
            ));
        }
        scores[position] = scorer.score();
    }
    Ok(scores.into_iter().zip(addresses).collect())
}

type RankedPage = Vec<(
    <FastRankingComputer as tantivy::collector::SortKeyComputer>::SortKey,
    DocAddress,
)>;
struct MatchBits;
struct SegmentBits(u32, tantivy_common::BitSet);
impl tantivy::collector::Collector for MatchBits {
    type Fruit = Vec<tantivy_common::BitSet>;
    type Child = SegmentBits;
    fn for_segment(
        &self,
        ordinal: u32,
        reader: &tantivy::SegmentReader,
    ) -> tantivy::Result<SegmentBits> {
        Ok(SegmentBits(
            ordinal,
            tantivy_common::BitSet::with_max_value(reader.max_doc().max(1)),
        ))
    }
    fn requires_scoring(&self) -> bool {
        false
    }
    fn merge_fruits(
        &self,
        mut fruits: Vec<(u32, tantivy_common::BitSet)>,
    ) -> tantivy::Result<Self::Fruit> {
        fruits.sort_unstable_by_key(|f| f.0);
        Ok(fruits.into_iter().map(|f| f.1).collect())
    }
}
impl tantivy::collector::SegmentCollector for SegmentBits {
    type Fruit = (u32, tantivy_common::BitSet);
    fn collect(&mut self, doc: u32, _score: f32) {
        self.1.insert(doc);
    }
    fn harvest(self) -> Self::Fruit {
        (self.0, self.1)
    }
}
