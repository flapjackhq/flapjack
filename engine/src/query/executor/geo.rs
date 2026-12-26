//! Geographic eligibility is part of the query, before counts, facets or top-K.
use super::QueryExecutor;
use crate::error::Result;
use crate::query::geo::{best_geoloc_for_filter, AroundRadius, GeoSearchInfo};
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
        let cells = if self.geo_acceleration {
            self.tantivy_schema
                .get_field("_geo_cells")
                .ok()
                .filter(|field| self.tantivy_schema.get_field_entry(*field).is_indexed())
                .map(|field| {
                    let clauses = crate::query::geo_acceleration::cell_cover(&params)
                        .into_iter()
                        .map(|cell| {
                            (
                                Occur::Should,
                                Box::new(tantivy::query::TermQuery::new(
                                    tantivy::Term::from_field_u64(field, cell),
                                    tantivy::schema::IndexRecordOption::Basic,
                                )) as Box<dyn Query>,
                            )
                        })
                        .collect();
                    BooleanQuery::new(clauses)
                        .weight(EnableScoring::disabled_from_searcher(searcher))
                })
                .transpose()?
        } else {
            None
        };
        let mut matches = HashMap::new();
        let mut chosen = self.geo_acceleration.then(HashMap::new);
        let mut nearest = BinaryHeap::new();
        for reader in searcher.segment_readers() {
            let coverage = cells
                .as_ref()
                .and_then(|_| crate::query::geo_acceleration::certificate(reader));
            let exact = cells
                .as_ref()
                .filter(|_| coverage.is_none())
                .map(|_| crate::index::geo_coordinates::open(reader))
                .transpose()?
                .flatten();
            let certified = exact.is_some() || coverage.is_some();
            let mut choices = HashMap::new();
            let mut exact_choices = crate::index::geo_coordinates::Memo::default();
            let select = |locations: &[(f64, f64)]| {
                best_geoloc_for_filter(locations, &params).map(|point| SelectedGeo {
                    point,
                    distance: params.distance_from_center(point.0, point.1),
                })
            };
            let store = (!certified)
                .then(|| reader.get_store_reader(8))
                .transpose()?;
            let mut scorer = weight.scorer(reader, 1.0)?;
            if let (true, Some(cells)) = (certified, &cells) {
                scorer = tantivy::query::intersect_scorers(
                    vec![scorer, cells.scorer(reader, 1.0)?],
                    reader.max_doc(),
                );
                tracing::debug!(segment=%reader.segment_id().uuid_string(), "geo certified path used");
            }
            #[cfg(test)]
            let mut examined = 0;
            #[cfg(test)]
            let mut skipped = false;
            let mut points = Vec::new();
            let mut cached = self.geo_acceleration.then(Vec::new);
            while scorer.doc() != TERMINATED {
                let id = scorer.doc();
                if !reader.is_deleted(id) {
                    #[cfg(test)]
                    {
                        examined += 1;
                    }
                    let selected = if let Some(exact) = &exact {
                        let key = crate::index::geo_coordinates::Locations::read(exact, id)?;
                        exact_choices.select(key, select)?
                    } else {
                        match &coverage {
                            Some(coverage) => match coverage.location_key(id) {
                                Some(key) => *choices
                                    .entry(key)
                                    .or_insert_with(|| select(coverage.locations(id))),
                                None => select(coverage.locations(id)),
                            },
                            _ => {
                                #[cfg(test)]
                                crate::query::geo_acceleration::note_query(0, 1, 0);
                                let stored: TantivyDocument =
                                    store.as_ref().expect("fallback store").get(id)?;
                                let locations = self.converter.geolocs_from_tantivy(&stored)?;
                                select(&locations)
                            }
                        }
                    };
                    if let Some(selected) = selected {
                        let distance = selected.distance;
                        #[cfg(test)]
                        if certified && self.geo_skip_candidate && !skipped {
                            skipped = true;
                            scorer.advance();
                            continue;
                        }
                        if automatic {
                            nearest.push(distance.unwrap_or(0.0) as u64);
                            if nearest.len() > 1000 {
                                nearest.pop();
                            }
                        }
                        if cached.is_none() {
                            points.push((id, distance.unwrap_or(0.0)));
                        }
                        if let Some(cached) = &mut cached {
                            cached.push((id, selected));
                        }
                    }
                }
                scorer.advance();
            }
            #[cfg(test)]
            if certified {
                crate::query::geo_acceleration::note_query(
                    1,
                    0,
                    (reader.num_docs() as usize).saturating_sub(examined),
                );
            }
            #[cfg(test)]
            assert!(cached.is_none() || points.capacity() == 0);
            if let (Some(chosen), Some(cached)) = (&mut chosen, cached) {
                chosen.insert(reader.segment_id(), cached);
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
        let inside =
            |distance: f64| automatic_radius.is_none_or(|radius| distance <= radius as f64 + 1.0);
        let mut eligible: HashMap<_, _> = matches
            .into_iter()
            .map(|(segment, matches)| {
                let ids = matches
                    .into_iter()
                    .filter(|(_, distance)| inside(*distance))
                    .map(|(id, _)| id)
                    .collect();
                (segment, Arc::new(ids))
            })
            .collect();
        let selections = chosen.map(|chosen| {
            Arc::new(
                chosen
                    .into_iter()
                    .map(|(segment, mut matches)| {
                        matches.retain(|(_, selected)| inside(selected.distance.unwrap_or(0.0)));
                        eligible.insert(segment, Arc::new(matches.iter().map(|p| p.0).collect()));
                        (segment, Arc::new(matches))
                    })
                    .collect(),
            )
        });
        let membership = GeoMatches {
            ids: Arc::new(eligible),
            selections,
        };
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
struct GeoMatches {
    ids: Arc<HashMap<SegmentId, Arc<Vec<DocId>>>>,
    selections: Option<GeoSelections>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SelectedGeo {
    pub(crate) point: (f64, f64),
    pub(crate) distance: Option<f64>,
}
pub(crate) type GeoSelections = Arc<HashMap<SegmentId, Arc<Vec<(DocId, SelectedGeo)>>>>;

pub(super) fn selections(query: &dyn Query) -> Option<GeoSelections> {
    query
        .downcast_ref::<BooleanQuery>()?
        .clauses()
        .iter()
        .find_map(|(_, clause)| {
            clause
                .downcast_ref::<GeoMatches>()
                .and_then(|matches| matches.selections.clone())
        })
}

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
            .ids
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

#[cfg(test)]
mod setting_tests {
    use super::*;
    #[test]
    fn geo_audit_setting_keeps_scan_location_memoization_off() {
        let root = tempfile::tempdir().unwrap();
        let index = crate::index::Index::create_in_dir(root.path()).unwrap();
        index
            .add_documents_simple(&[
                serde_json::json!({"objectID":"point","_geoloc":{"lat":0,"lng":0}}),
            ])
            .unwrap();
        let mut executor = QueryExecutor::new(index.converter(), index.inner().schema()).with_geo(
            Some(crate::query::geo::GeoParams {
                around: Some(crate::query::geo::GeoPoint { lat: 0., lng: 0. }),
                around_radius: Some(AroundRadius::All),
                ..Default::default()
            }),
        );
        let searcher = index.reader().searcher();
        for enabled in [false, true] {
            executor.geo_acceleration = enabled;
            let (query, _) = executor
                .prepare_geo(&searcher, Box::new(tantivy::query::AllQuery))
                .unwrap();
            assert_eq!(
                selections(query.as_ref()).is_some(),
                enabled,
                "the single setting must also gate request-local geo memoization"
            );
        }
    }
}
