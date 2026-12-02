use super::facet_collector::{PreparedFacetCollector, PreparedFacetCounts};
use super::metrics::QueryPhase;
use super::QueryExecutor;
use crate::error::Result;
use crate::index::manager::{
    FastRankingComputer, GlobalRankingCollector, GlobalRankingPlan, RankingCollectionMode,
};
use crate::types::ScoredDocument;
use std::sync::Arc;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{AllQuery, BooleanQuery, EnableScoring, Occur, Query};
use tantivy::Searcher;
use tantivy::{DocAddress, DocSet};

impl QueryExecutor {
    pub(crate) fn with_global_ranking(mut self, plan: Option<Arc<GlobalRankingPlan>>) -> Self {
        self.global_ranking = plan;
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

    pub(crate) fn execute_global_ranking(
        &self,
        searcher: &Searcher,
        query: Box<dyn Query>,
        plan: Arc<GlobalRankingPlan>,
        (limit, offset): (usize, usize),
        facets: Option<PreparedFacetCollector>,
    ) -> Result<(Vec<ScoredDocument>, usize, PreparedFacetCounts)> {
        let start = std::time::Instant::now();
        let window = limit.saturating_add(offset);
        if window > 0 {
            if let Some(computer) = FastRankingComputer::prepare(
                Arc::clone(&plan),
                searcher,
                &self.converter,
                &self.tantivy_schema,
            )? {
                let collector = TopDocs::with_limit(window).order_by(computer.clone());
                let (total, selected, facets) =
                    if facets.is_none() && computer.is_static() && is_all_matches(query.as_ref()) {
                        (
                            searcher.num_docs() as usize,
                            computer.all_matches(searcher, window)?,
                            PreparedFacetCounts::default(),
                        )
                    } else if let Some(facets) = facets {
                        self.search_bounded(searcher, query.as_ref(), &(Count, collector, facets))?
                    } else {
                        let (total, selected) =
                            self.search_bounded(searcher, query.as_ref(), &(Count, collector))?;
                        (total, selected, PreparedFacetCounts::default())
                    };
                computer.check_errors()?;
                self.observe_phase(QueryPhase::Collect, start);
                self.set_matched_docs(total);
                self.set_candidates_collected(total);
                let start = std::time::Instant::now();
                let addresses = selected
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .map(|(_, address)| address)
                    .collect();
                let scored = score_retained(searcher, query.as_ref(), addresses)?;
                self.observe_phase(QueryPhase::Rank, start);
                let start = std::time::Instant::now();
                let documents = self.reconstruct_documents(searcher, scored)?;
                self.observe_phase(QueryPhase::Fetch, start);
                return Ok((documents, total, facets));
            }
        }
        let make = |mode| {
            GlobalRankingCollector::new(
                Arc::clone(&plan),
                Arc::clone(&self.converter),
                self.tantivy_schema.clone(),
                mode,
            )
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
        });
        let (total, selection, facets) = if let Some(facets) = facets {
            self.search_bounded(searcher, query.as_ref(), &(Count, collector, facets))?
        } else {
            let (count, selection) =
                self.search_bounded(searcher, query.as_ref(), &(Count, collector))?;
            (count, selection, PreparedFacetCounts::default())
        };
        self.observe_phase(QueryPhase::Collect, start);
        self.set_matched_docs(total);
        self.set_candidates_collected(total);
        let start = std::time::Instant::now();
        let documents = selection
            .documents
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();
        self.observe_phase(QueryPhase::Rank, start);
        self.observe_phase(QueryPhase::Fetch, std::time::Instant::now());
        Ok((documents, total, facets))
    }
}

// A wrapper around AllQuery is common even without filters. Never bypass an
// exclusion or any other clause when using the index's complete static order.
fn is_all_matches(query: &dyn Query) -> bool {
    if query.is::<AllQuery>() {
        return true;
    }
    query.downcast_ref::<BooleanQuery>().is_some_and(|boolean| {
        let clauses = boolean.clauses();
        clauses.len() == 1
            && clauses[0].0 != Occur::MustNot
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
