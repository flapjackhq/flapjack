//! Geographic eligibility is part of the query, before counts, facets or top-K.
use super::QueryExecutor;
use crate::error::Result;
use crate::query::geo::{best_geoloc_for_filter, extract_all_geolocs, AroundRadius, GeoSearchInfo};
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use tantivy::index::SegmentId;
use tantivy::query::{
    BooleanQuery, ConstScorer, EnableScoring, Explanation, Occur, Query, Scorer, Weight,
};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TantivyDocument, TERMINATED};

impl QueryExecutor {
    pub(crate) fn with_geo(mut self, geo: Option<crate::query::geo::GeoParams>) -> Self {
        self.geo = geo.filter(|params| params.has_geo_filter());
        self
    }

    pub(super) fn prepare_geo(
        &self,
        searcher: &Searcher,
        query: Box<dyn Query>,
    ) -> Result<(Box<dyn Query>, Option<GeoSearchInfo>)> {
        let Some(mut params) = self.geo.clone() else {
            return Ok((query, None));
        };
        let automatic = params.has_around() && params.around_radius.is_none();
        let weight = query.weight(EnableScoring::disabled_from_searcher(searcher))?;
        let mut matches = HashMap::new();
        let mut nearest = BinaryHeap::new();
        // Keep addresses and distances, never decoded records. Visit every match
        // once so no textual shortlist can discard geographic eligibility.
        for reader in searcher.segment_readers() {
            let store = reader.get_store_reader(8)?;
            let mut scorer = weight.scorer(reader, 1.0)?;
            let mut points = Vec::new();
            while scorer.doc() != TERMINATED {
                let id = scorer.doc();
                if !reader.is_deleted(id) {
                    let stored: TantivyDocument = store.get(id)?;
                    let doc =
                        self.converter
                            .from_tantivy(stored, &self.tantivy_schema, String::new())?;
                    let locations = extract_all_geolocs(doc.fields.get("_geoloc"));
                    if let Some((lat, lng)) = best_geoloc_for_filter(&locations, &params) {
                        let distance = params.distance_from_center(lat, lng).unwrap_or(0.0);
                        if automatic {
                            nearest.push(distance as u64);
                            if nearest.len() > 1000 {
                                nearest.pop();
                            }
                        }
                        points.push((id, distance));
                    }
                }
                scorer.advance();
            }
            matches.insert(reader.segment_id(), points);
        }
        // Preserve the existing density policy, now over all eligible matches.
        let automatic_radius = automatic.then(|| {
            nearest
                .peek()
                .copied()
                .unwrap_or(0)
                .max(params.minimum_around_radius.unwrap_or(0))
        });
        if let Some(radius) = automatic_radius {
            params.around_radius = Some(AroundRadius::Meters(radius.saturating_add(1)));
        }
        let eligible = matches
            .into_iter()
            .map(|(segment, matches)| {
                let ids = matches
                    .into_iter()
                    .filter(|(_, distance)| {
                        automatic_radius.is_none_or(|radius| *distance <= radius as f64 + 1.0)
                    })
                    .map(|(id, _)| id)
                    .collect();
                (segment, Arc::new(ids))
            })
            .collect();
        let membership = GeoMatches(Arc::new(eligible));
        Ok((
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, query),
                (Occur::Must, Box::new(membership)),
            ])),
            Some(GeoSearchInfo {
                params,
                automatic_radius,
            }),
        ))
    }
}

#[derive(Debug, Clone)]
struct GeoMatches(Arc<HashMap<SegmentId, Arc<Vec<DocId>>>>);

struct GeoDocSet {
    ids: Arc<Vec<DocId>>,
    cursor: usize,
}
impl DocSet for GeoDocSet {
    fn advance(&mut self) -> DocId {
        self.cursor = self.cursor.saturating_add(1).min(self.ids.len());
        self.doc()
    }
    fn seek(&mut self, target: DocId) -> DocId {
        self.cursor += self.ids[self.cursor..].partition_point(|id| *id < target);
        self.doc()
    }
    fn doc(&self) -> DocId {
        self.ids.get(self.cursor).copied().unwrap_or(TERMINATED)
    }
    fn size_hint(&self) -> u32 {
        (self.ids.len() - self.cursor) as u32
    }
}
impl Query for GeoMatches {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}
impl Weight for GeoMatches {
    fn scorer(&self, reader: &SegmentReader, _: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let ids = self
            .0
            .get(&reader.segment_id())
            .cloned()
            .unwrap_or_default();
        Ok(Box::new(ConstScorer::new(
            GeoDocSet { ids, cursor: 0 },
            0.0,
        )))
    }
    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(tantivy::TantivyError::InvalidArgument(
                "record outside geographic query".into(),
            ));
        }
        Ok(Explanation::new("geographic eligibility", 0.0))
    }
}
