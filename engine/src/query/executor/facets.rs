//! Facet collection and distinct deduplication for search results. Executes queries with tantivy collectors, extracts and trims facet counts, and deduplicates documents by attribute value with configurable group limits.
use super::distinct::{group_count, DistinctGroups};
use super::facet_collector::{PreparedFacetCollector, PreparedFacetCounts};
use super::metrics::{CollectorFallback, QueryExecutionPath, QueryPhase};
use super::QueryExecutor;
use crate::error::Result;
use crate::types::{FacetCount, FacetRequest, FacetStats, SearchResult, Sort};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::Query as TantivyQuery;
use tantivy::Searcher;

/// Groups sort, pagination, facet, and distinct parameters for faceted search execution.
pub struct FacetSearchParams<'a> {
    pub sort: Option<&'a Sort>,
    pub limit: usize,
    pub offset: usize,
    pub has_text_query: bool,
    pub facet_requests: Option<&'a [FacetRequest]>,
    pub distinct_count: Option<u32>,
}

impl QueryExecutor {
    /// Execute a search with optional facet requests, applying filters, sorting, and pagination. If facet requests are provided and non-empty, delegates to execute_with_facets_internal for full facet collection; otherwise executes a standard search without facets. Optionally deduplicates results by the configured distinct attribute.
    ///
    /// # Arguments
    /// - searcher: Tantivy searcher instance
    /// - query: The search query
    /// - filter: Optional filter to apply before searching
    /// - params: FacetSearchParams containing sort, limit, offset, has_text_query, facet_requests, and distinct_count
    ///
    /// # Returns
    /// SearchResult with documents, total count, and facet data. The facets map is empty if no facets were requested.
    pub fn execute_with_facets(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        filter: Option<&crate::types::Filter>,
        params: &FacetSearchParams<'_>,
    ) -> Result<SearchResult> {
        self.execute_with_facets_and_optional_boosts(searcher, query, filter, params, &[])
    }

    /// Execute a faceted search while attributing optional-query boosts to the
    /// same invocation-local prepare phase as short-query expansion and filters.
    pub(crate) fn execute_with_facets_and_optional_boosts(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        filter: Option<&crate::types::Filter>,
        params: &FacetSearchParams<'_>,
        optional_boosts: &[(String, String, f32)],
    ) -> Result<SearchResult> {
        self.execute_with_rule_membership(searcher, query, filter, params, optional_boosts, &[])
            .map(|(result, _)| result)
    }

    /// Capture rule-document membership from the same prepared query used by
    /// the collectors, before top-N collection or distinct can discard a hit.
    pub(crate) fn execute_with_rule_membership(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        filter: Option<&crate::types::Filter>,
        params: &FacetSearchParams<'_>,
        optional_boosts: &[(String, String, f32)],
        rule_ids: &[String],
    ) -> Result<(SearchResult, std::collections::HashSet<String>)> {
        let count_only = params.limit == 0 && params.offset == 0;
        let facet_requests = params
            .facet_requests
            .filter(|requests| !requests.is_empty());
        let execution_path = match (count_only, facet_requests, params.sort) {
            (true, _, _) => QueryExecutionPath::CountOnly,
            (false, Some(_), _) => QueryExecutionPath::RelevanceFacets,
            (false, None, None | Some(Sort::ByRelevance)) => QueryExecutionPath::Relevance,
            (false, None, Some(Sort::ByField { .. } | Sort::ByFields { .. }))
                if params.has_text_query =>
            {
                QueryExecutionPath::SortFallback
            }
            (false, None, Some(Sort::ByField { .. } | Sort::ByFields { .. })) => {
                QueryExecutionPath::SortFast
            }
        };
        let _phase_guard = self.begin_phase_report(searcher, execution_path);
        let mut matching_rule_ids = std::collections::HashSet::new();
        let mut geo_info = None;
        let groups = self.distinct_groups(params.distinct_count);
        let groups = groups.as_ref();
        let mut result = (|| {
            let expanded_query = self.expand_short_query_with_searcher(query, searcher)?;
            let prepare_started_at = std::time::Instant::now();
            let boosted_query = self.apply_optional_boosts(expanded_query, optional_boosts)?;
            let final_query = self.apply_filter(boosted_query, filter)?;
            let (final_query, info) = self.prepare_geo(searcher, final_query)?;
            geo_info = info;
            self.observe_phase(QueryPhase::Prepare, prepare_started_at);
            matching_rule_ids = self.matching_rule_ids(searcher, final_query.as_ref(), rule_ids)?;

            if let Some(facets) = facet_requests {
                return self.execute_with_facets_internal(
                    searcher,
                    final_query,
                    facets,
                    params,
                    groups,
                );
            }
            if count_only {
                let collect_started_at = std::time::Instant::now();
                let counted = self
                    .tagged
                    .as_ref()
                    .filter(|_| groups.is_none())
                    .map(|r| r.count_then_rank(searcher, final_query.as_ref(), 0))
                    .transpose()?
                    .flatten();
                let (count, grouped) = match counted {
                    Some((count, _)) => (count, None),
                    None => self.search_bounded(
                        searcher,
                        final_query.as_ref(),
                        &(Count, group_count(groups, searcher)),
                    )?,
                };
                let count = self
                    .tagged
                    .as_ref()
                    .and_then(|r| r.count.estimated_total())
                    .unwrap_or(count);
                self.observe_phase(QueryPhase::Collect, collect_started_at);
                self.set_matched_docs(count);
                self.set_candidates_collected(0);
                let (documents, total) = self.apply_distinct_if_requested(
                    Vec::new(),
                    grouped.unwrap_or(count),
                    params.distinct_count,
                    groups.is_some(),
                )?;
                return Ok(SearchResult {
                    tag_report: None,
                    documents,
                    total,
                    facets: HashMap::new(),
                    facets_stats: HashMap::new(),
                    user_data: Vec::new(),
                    applied_rules: Vec::new(),
                    parsed_query: self.query_text.clone(),
                    exhaustive_facet_values: true,
                    exhaustive_facets_count: true,
                    exhaustive_rules_match: true,
                    query_after_removal: None,
                    rendering_content: None,
                    geo: None,
                    effective_around_lat_lng: None,
                    effective_around_radius: None,
                    effective_enable_synonyms: None,
                    exhaustive_nb_hits: true,
                });
            }

            let (documents, total) = match params.sort {
                None | Some(Sort::ByRelevance) => self.execute_relevance_sort(
                    searcher,
                    final_query,
                    params.limit,
                    params.offset,
                    groups,
                )?,
                // With or without a text query, explicit field order is global.
                Some(Sort::ByField { field, order }) => {
                    let (documents, total, _) = self.execute_pure_sort_internal(
                        searcher,
                        final_query,
                        &super::sorting::SortExecutionParams {
                            field,
                            order,
                            limit: params.limit,
                            offset: params.offset,
                        },
                        None,
                        groups,
                    )?;
                    (documents, total)
                }
                Some(Sort::ByFields { fields }) => {
                    let (documents, total, _) = self.execute_exact_field_sort(
                        searcher,
                        final_query,
                        fields.clone(),
                        (params.limit, params.offset),
                        None,
                        groups,
                    )?;
                    (documents, total)
                }
            };

            let (documents, total) = self.apply_distinct_if_requested(
                documents,
                total,
                params.distinct_count,
                groups.is_some(),
            )?;

            Ok(SearchResult {
                tag_report: None,
                documents,
                total,
                facets: HashMap::new(),
                facets_stats: HashMap::new(),
                user_data: Vec::new(),
                applied_rules: Vec::new(),
                parsed_query: self.query_text.clone(),
                exhaustive_facet_values: true,
                exhaustive_facets_count: true,
                exhaustive_rules_match: true,
                query_after_removal: None,
                rendering_content: None,
                geo: None,
                effective_around_lat_lng: None,
                effective_around_radius: None,
                effective_enable_synonyms: None,
                exhaustive_nb_hits: true,
            })
        })()?;
        result.geo = geo_info;
        result.exhaustive_nb_hits &= groups.is_none_or(|groups| groups.exhaustive())
            && self.tagged.as_ref().is_none_or(|r| r.count.exhaustive());
        Ok((result, matching_rule_ids))
    }

    /// Execute a search with facet collection and optional distinct deduplication. Handles both relevance-based and field-based sorting with optional custom ranking, applies pagination with document reconstruction, and extracts count-based and numeric statistics for facets. When limit and offset are both 0, skips document reconstruction but still collects complete facet data.
    ///
    /// # Arguments
    /// - searcher: Tantivy searcher instance
    /// - query: The search query (already filtered)
    /// - facet_requests: Facet paths to collect
    /// - params: FacetSearchParams containing sort, limit, offset, has_text_query, and distinct_count
    ///
    /// # Returns
    /// SearchResult with documents (sorted and paginated), total count, facet counts sorted by frequency, statistics for numeric facets (min/max/avg/sum), and exhaustive_facet_values flag indicating if all unique facet values are included.
    pub(crate) fn execute_with_facets_internal(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        facet_requests: &[FacetRequest],
        params: &FacetSearchParams<'_>,
        groups: Option<&Arc<DistinctGroups>>,
    ) -> Result<SearchResult> {
        let sort = params.sort;
        let limit = params.limit;
        let offset = params.offset;
        let has_text_query = params.has_text_query;
        let distinct_count = params.distinct_count;

        let mut facet_collector = PreparedFacetCollector::for_field("_facets");
        for req in facet_requests {
            facet_collector.add_facet(&req.path);
        }

        tracing::debug!(
            "[FACET_SORT] sort={:?} has_text_query={} limit={} offset={}",
            sort,
            has_text_query,
            limit,
            offset
        );

        if limit == 0 && offset == 0 {
            CollectorFallback::FacetBypass.record();
            let collect_started_at = std::time::Instant::now();
            let (count, facets, grouped) = self.search_bounded(
                searcher,
                query.as_ref(),
                &(Count, facet_collector, group_count(groups, searcher)),
            )?;
            self.observe_phase(QueryPhase::Collect, collect_started_at);
            self.set_matched_docs(count);
            self.set_candidates_collected(0);
            let (documents, total) = self.apply_distinct_if_requested(
                Vec::new(),
                grouped.unwrap_or(count),
                distinct_count,
                groups.is_some(),
            )?;
            let facet_started_at = std::time::Instant::now();
            let (facets, facets_stats, exhaustive_facet_values) =
                self.extract_facet_counts_and_stats(&facets, facet_requests);
            self.observe_phase(QueryPhase::FacetExtract, facet_started_at);
            return Ok(SearchResult {
                tag_report: None,
                documents,
                total,
                facets,
                facets_stats,
                user_data: Vec::new(),
                applied_rules: Vec::new(),
                parsed_query: self.query_text.clone(),
                exhaustive_facet_values,
                exhaustive_facets_count: true,
                exhaustive_rules_match: true,
                query_after_removal: None,
                rendering_content: None,
                geo: None,
                effective_around_lat_lng: None,
                effective_around_radius: None,
                effective_enable_synonyms: None,
                exhaustive_nb_hits: true,
            });
        }

        let ranking = self.ranking_plan();
        let (documents, total, facet_counts) = match sort {
            None | Some(Sort::ByRelevance) if ranking.is_some() => self.execute_global_ranking(
                searcher,
                query,
                ranking.unwrap(),
                (limit, offset),
                Some(facet_collector),
                groups,
            )?,
            None | Some(Sort::ByRelevance) => {
                CollectorFallback::FacetBypass.record();
                let prelim_limit = if self
                    .settings
                    .as_ref()
                    .and_then(|s| s.custom_ranking.as_ref())
                    .is_some()
                {
                    (limit + offset).saturating_mul(3).max(50)
                } else {
                    limit + offset
                };
                let top_collector = TopDocs::with_limit(prelim_limit).order_by_score();
                let collect_started_at = std::time::Instant::now();
                let (count, mut top_docs, facets) = self.search_bounded(
                    searcher,
                    query.as_ref(),
                    &(Count, top_collector, facet_collector),
                )?;
                self.observe_phase(QueryPhase::Collect, collect_started_at);
                self.set_matched_docs(count);
                self.set_candidates_collected(top_docs.len());
                let rank_started_at = std::time::Instant::now();
                let query_terms: Vec<String> = self
                    .query_text
                    .split_whitespace()
                    .map(|s| s.to_lowercase())
                    .collect();
                top_docs = self.apply_tier2_and_custom_ranking(searcher, top_docs, &query_terms)?;
                self.observe_phase(QueryPhase::Rank, rank_started_at);
                let final_docs = top_docs.into_iter().skip(offset).take(limit).collect();
                let fetch_started_at = std::time::Instant::now();
                let docs = self.reconstruct_documents(searcher, final_docs)?;
                self.observe_phase(QueryPhase::Fetch, fetch_started_at);
                let report = self.phase_report();
                tracing::debug!(
                    "[FACET_INT] search={:?} tier2={:?} reconstruct={:?} prelim_limit={} count={}",
                    std::time::Duration::from_nanos(report.collect_ns),
                    std::time::Duration::from_nanos(report.rank_ns),
                    std::time::Duration::from_nanos(report.fetch_ns),
                    prelim_limit,
                    count
                );
                if groups.is_some() {
                    // No column ranker here: group the page as before, by stored value.
                    let (docs, count) = self.apply_distinct(docs, count, 1)?;
                    (docs, count, facets)
                } else {
                    (docs, count, facets)
                }
            }
            Some(Sort::ByField { field, order }) => self.execute_pure_sort_internal(
                searcher,
                query,
                &super::sorting::SortExecutionParams {
                    field,
                    order,
                    limit,
                    offset,
                },
                Some(facet_collector),
                groups,
            )?,
            Some(Sort::ByFields { fields }) => self.execute_exact_field_sort(
                searcher,
                query,
                fields.clone(),
                (limit, offset),
                Some(facet_collector),
                groups,
            )?,
        };

        let (documents, total) =
            self.apply_distinct_if_requested(documents, total, distinct_count, groups.is_some())?;

        let facet_started_at = std::time::Instant::now();
        let (facets, facets_stats, exhaustive_facet_values) =
            self.extract_facet_counts_and_stats(&facet_counts, facet_requests);
        self.observe_phase(QueryPhase::FacetExtract, facet_started_at);
        Ok(SearchResult {
            tag_report: None,
            documents,
            total,
            facets,
            facets_stats,
            user_data: Vec::new(),
            applied_rules: Vec::new(),
            parsed_query: self.query_text.clone(),
            exhaustive_facet_values,
            exhaustive_facets_count: true,
            exhaustive_rules_match: true,
            query_after_removal: None,
            rendering_content: None,
            geo: None,
            effective_around_lat_lng: None,
            effective_around_radius: None,
            effective_enable_synonyms: None,
            exhaustive_nb_hits: true,
        })
    }

    /// Deduplicate documents by attribute value when a positive distinct count
    /// is requested; otherwise pass the documents and total through unchanged.
    /// `grouped`: distinct 1 was counted and ranked by group over every
    /// match, so the documents are already one per group.
    fn apply_distinct_if_requested(
        &self,
        documents: Vec<crate::types::ScoredDocument>,
        total: usize,
        distinct_count: Option<u32>,
        grouped: bool,
    ) -> Result<(Vec<crate::types::ScoredDocument>, usize)> {
        match distinct_count {
            Some(1) if grouped => Ok((documents, total)),
            Some(distinct) if distinct > 0 => self.apply_distinct(documents, total, distinct),
            _ => Ok((documents, total)),
        }
    }

    /// Deduplicate documents by attribute value, keeping at most distinct_count documents per group. A document without one string, number or boolean value is its own group. Returns group count as total.
    ///
    /// # Arguments
    /// - `documents`: Search result documents to deduplicate
    /// - `original_total`: Original hit count before deduplication
    /// - `distinct_count`: Maximum documents to keep per group
    ///
    /// # Returns
    /// Deduplicated documents and number of unique groups.
    pub(crate) fn apply_distinct(
        &self,
        documents: Vec<crate::types::ScoredDocument>,
        original_total: usize,
        distinct_count: u32,
    ) -> Result<(Vec<crate::types::ScoredDocument>, usize)> {
        let attr_name = match &self.settings {
            Some(s) => match &s.attribute_for_distinct {
                Some(attr) => attr,
                None => return Ok((documents, original_total)),
            },
            None => return Ok((documents, original_total)),
        };

        let mut seen: HashMap<String, u32> = HashMap::new();
        let mut own_groups = 0;
        let mut deduplicated = Vec::new();

        for doc in documents {
            let key = match doc.document.fields.get(attr_name) {
                Some(crate::types::FieldValue::Text(s)) => s.clone(),
                Some(crate::types::FieldValue::Integer(i)) => i.to_string(),
                Some(crate::types::FieldValue::Float(f)) => f.round().to_string(),
                Some(crate::types::FieldValue::Bool(b)) => b.to_string(),
                _ => {
                    own_groups += 1;
                    deduplicated.push(doc);
                    continue;
                }
            };

            let count = seen.entry(key.clone()).or_insert(0);
            if *count < distinct_count {
                *count += 1;
                deduplicated.push(doc);
            }
        }

        let group_count = if deduplicated.is_empty() {
            0
        } else {
            seen.len() + own_groups
        };
        Ok((deduplicated, group_count))
    }

    /// Limit facet values to the configured maximum per facet. Uses explicit max_values_per_facet override, falls back to settings, defaults to 100, capped at 1000.
    ///
    /// # Arguments
    /// - `facets`: HashMap of facet field names to their counts
    /// - `_requests`: Facet requests (currently unused)
    ///
    /// # Returns
    /// Facets with each field's counts limited to the maximum.
    pub(crate) fn trim_facet_counts(
        &self,
        facets: HashMap<String, Vec<FacetCount>>,
        _requests: &[FacetRequest],
    ) -> HashMap<String, Vec<FacetCount>> {
        let limit = self.facet_value_limit();
        facets
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().take(limit).collect()))
            .collect()
    }

    fn facet_value_limit(&self) -> usize {
        facet_value_limit(self.max_values_per_facet, self.settings.as_deref())
    }

    /// Extract exact facet counts and numeric statistics from collected child values.
    pub(crate) fn extract_facet_counts_and_stats(
        &self,
        facet_counts: &PreparedFacetCounts,
        requests: &[FacetRequest],
    ) -> (
        HashMap<String, Vec<FacetCount>>,
        HashMap<String, FacetStats>,
        bool,
    ) {
        let limit = self.facet_value_limit();
        let mut result = HashMap::new();
        let mut stats = HashMap::new();
        let mut exhaustive_facet_values = true;

        for req in requests {
            let value_query = req
                .value_query
                .as_deref()
                .filter(|q| !q.is_empty())
                .map(str::to_lowercase);
            let (all_counts, facet_stats) = attribute_counts(facet_counts, req);
            let unique_count = all_counts.len();
            self.add_facet_cardinality(unique_count);

            if let Some(facet_stats) = facet_stats {
                stats.insert(req.field.clone(), facet_stats);
            }
            let (counts, truncated) =
                filter_and_limit_facet_counts(all_counts, value_query.as_deref(), limit);
            result
                .entry(req.field.clone())
                .or_insert_with(Vec::new)
                .extend(counts);

            if (value_query.is_some() && truncated)
                || (value_query.is_none() && unique_count > limit)
            {
                exhaustive_facet_values = false;
            }
        }

        (result, stats, exhaustive_facet_values)
    }
}

/// Values returned per facet: the request's `maxValuesPerFacet`, else the
/// index setting, else 100; never more than 1,000.
pub const MAX_FACET_VALUES: usize = 1_000;

pub(crate) fn facet_value_limit(
    requested: Option<usize>,
    settings: Option<&crate::index::settings::IndexSettings>,
) -> usize {
    requested
        .or_else(|| settings.map(|settings| settings.max_values_per_facet as usize))
        .unwrap_or(100)
        .min(MAX_FACET_VALUES)
}

/// Every value of one requested attribute with its exact count, unordered,
/// and its `facets_stats` (`None` unless every value is a finite number).
/// The one reading of collected counts: requests and the prepared facet
/// table both use it, so their values and stats cannot differ.
pub(crate) fn attribute_counts(
    facet_counts: &PreparedFacetCounts,
    req: &FacetRequest,
) -> (Vec<FacetCount>, Option<FacetStats>) {
    let all_counts: Vec<FacetCount> = facet_counts
        .get(&req.path)
        .map(|(facet, count)| FacetCount {
            path: clean_facet_path(req, facet),
            count,
        })
        .collect();
    let stats = numeric_facet_stats(&all_counts);
    (all_counts, stats)
}

fn clean_facet_path(req: &FacetRequest, facet: &tantivy::schema::Facet) -> String {
    let path_str = facet.to_path_string();
    let trimmed = path_str.trim_start_matches('/');
    let prefix = format!("{}/", req.path.trim_start_matches('/'));
    trimmed.strip_prefix(&prefix).unwrap_or(trimmed).to_string()
}

fn compare_facet_counts(a: &FacetCount, b: &FacetCount) -> Ordering {
    b.count.cmp(&a.count).then_with(|| a.path.cmp(&b.path))
}

fn filter_and_limit_facet_counts(
    all_counts: Vec<FacetCount>,
    value_query: Option<&str>,
    limit: usize,
) -> (Vec<FacetCount>, bool) {
    let mut counts = match value_query {
        Some(query) => all_counts
            .into_iter()
            .filter(|facet_count| {
                let leaf = facet_count
                    .path
                    .rsplit(" > ")
                    .next()
                    .unwrap_or(&facet_count.path);
                leaf.to_lowercase().contains(query)
            })
            .collect(),
        None => all_counts,
    };
    let truncated = counts.len() > limit;
    sort_and_truncate_facet_counts(&mut counts, limit);
    (counts, truncated)
}

/// Keeps the `limit` values with the most records, in today's order: count
/// descending, then value ascending (a total order, so any prefix of a longer
/// list equals the shorter list).
pub(crate) fn sort_and_truncate_facet_counts(counts: &mut Vec<FacetCount>, limit: usize) {
    if counts.len() > limit {
        counts.select_nth_unstable_by(limit, compare_facet_counts);
        counts.truncate(limit);
    }
    counts.sort_by(compare_facet_counts);
}

fn numeric_facet_stats(counts: &[FacetCount]) -> Option<FacetStats> {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut sum = 0.0;
    let mut total_count = 0_u64;

    for facet_count in counts {
        let value = facet_count.path.parse::<f64>().ok()?;
        if !value.is_finite() {
            return None;
        }
        min = min.min(value);
        max = max.max(value);
        sum += value * facet_count.count as f64;
        total_count += facet_count.count;
    }
    (total_count > 0).then_some(FacetStats {
        min,
        max,
        avg: sum / total_count as f64,
        sum,
    })
}

#[cfg(test)]
mod tests {
    use crate::index::document::DocumentConverter;
    use crate::index::schema::Schema;
    use crate::index::settings::IndexSettings;
    use crate::query::executor::QueryExecutor;
    use crate::types::{Document, FacetCount, FacetRequest, FieldValue, ScoredDocument};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn make_executor(
        settings: Option<IndexSettings>,
        max_values_per_facet: Option<usize>,
    ) -> QueryExecutor {
        let schema = Schema::builder().build();
        let tantivy_schema = schema.to_tantivy();
        let converter = Arc::new(DocumentConverter::new(&schema, &tantivy_schema).unwrap());
        QueryExecutor::new(converter, tantivy_schema)
            .with_settings(settings.map(Arc::new))
            .with_max_values_per_facet(max_values_per_facet)
    }

    fn scored_doc(id: &str, fields: Vec<(&str, FieldValue)>) -> ScoredDocument {
        ScoredDocument {
            document: Document {
                id: id.to_string(),
                fields: fields
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            },
            score: 1.0,
        }
    }

    /// Helper to construct a HashMap of facet counts from field names and count entries. Used in tests to build expected data structures.
    fn facet_counts(entries: Vec<(&str, Vec<(&str, u64)>)>) -> HashMap<String, Vec<FacetCount>> {
        entries
            .into_iter()
            .map(|(field, counts)| {
                (
                    field.to_string(),
                    counts
                        .into_iter()
                        .map(|(path, count)| FacetCount {
                            path: path.to_string(),
                            count,
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn empty_requests() -> Vec<FacetRequest> {
        vec![]
    }

    // --- trim_facet_counts ---

    #[test]
    fn trim_default_limit_100() {
        let executor = make_executor(None, None);
        let entries: Vec<(&str, u64)> = (0..150).map(|i| ("val", i as u64)).collect();
        let input = facet_counts(vec![("category", entries)]);
        let result = executor.trim_facet_counts(input, &empty_requests());
        assert_eq!(result["category"].len(), 100);
    }

    #[test]
    fn trim_explicit_override() {
        let executor = make_executor(None, Some(5));
        let entries: Vec<(&str, u64)> = (0..20).map(|i| ("val", i as u64)).collect();
        let input = facet_counts(vec![("category", entries)]);
        let result = executor.trim_facet_counts(input, &empty_requests());
        assert_eq!(result["category"].len(), 5);
    }

    #[test]
    fn trim_from_settings() {
        let settings = IndexSettings {
            max_values_per_facet: 3,
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let entries: Vec<(&str, u64)> = (0..10).map(|i| ("val", i as u64)).collect();
        let input = facet_counts(vec![("category", entries)]);
        let result = executor.trim_facet_counts(input, &empty_requests());
        assert_eq!(result["category"].len(), 3);
    }

    #[test]
    fn trim_capped_at_1000() {
        let executor = make_executor(None, Some(5000));
        let entries: Vec<(&str, u64)> = (0..2000).map(|i| ("val", i as u64)).collect();
        let input = facet_counts(vec![("category", entries)]);
        let result = executor.trim_facet_counts(input, &empty_requests());
        assert_eq!(result["category"].len(), 1000);
    }

    #[test]
    fn trim_empty_facets() {
        let executor = make_executor(None, None);
        let input: HashMap<String, Vec<FacetCount>> = HashMap::new();
        let result = executor.trim_facet_counts(input, &empty_requests());
        assert!(result.is_empty());
    }

    #[test]
    fn trim_override_beats_settings() {
        let settings = IndexSettings {
            max_values_per_facet: 50,
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), Some(2));
        let entries: Vec<(&str, u64)> = (0..20).map(|i| ("val", i as u64)).collect();
        let input = facet_counts(vec![("category", entries)]);
        let result = executor.trim_facet_counts(input, &empty_requests());
        assert_eq!(result["category"].len(), 2);
    }

    // --- apply_distinct ---

    #[test]
    fn distinct_no_settings_passthrough() {
        let executor = make_executor(None, None);
        let docs = vec![
            scored_doc("1", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("2", vec![("cat", FieldValue::Text("a".into()))]),
        ];
        let (result, total) = executor.apply_distinct(docs, 10, 1).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(total, 10);
    }

    #[test]
    fn distinct_no_attribute_passthrough() {
        let settings = IndexSettings {
            attribute_for_distinct: None,
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let docs = vec![
            scored_doc("1", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("2", vec![("cat", FieldValue::Text("a".into()))]),
        ];
        let (result, total) = executor.apply_distinct(docs, 10, 1).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(total, 10);
    }

    /// Verify that distinct_count=1 keeps only one document per attribute value group.
    #[test]
    fn distinct_count_1_deduplicates() {
        let settings = IndexSettings {
            attribute_for_distinct: Some("cat".to_string()),
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let docs = vec![
            scored_doc("1", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("2", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("3", vec![("cat", FieldValue::Text("b".into()))]),
        ];
        let (result, total) = executor.apply_distinct(docs, 100, 1).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].document.id, "1");
        assert_eq!(result[1].document.id, "3");
        assert_eq!(total, 2); // 2 groups
    }

    /// Verify that distinct_count=2 allows up to two documents per attribute value group.
    #[test]
    fn distinct_count_2_allows_two_per_group() {
        let settings = IndexSettings {
            attribute_for_distinct: Some("cat".to_string()),
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let docs = vec![
            scored_doc("1", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("2", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("3", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("4", vec![("cat", FieldValue::Text("b".into()))]),
        ];
        let (result, total) = executor.apply_distinct(docs, 100, 2).unwrap();
        assert_eq!(result.len(), 3); // 2 from "a", 1 from "b"
        assert_eq!(total, 2); // 2 groups
    }

    /// A document without the distinct attribute is its own group.
    #[test]
    fn distinct_missing_field_is_its_own_group() {
        let settings = IndexSettings {
            attribute_for_distinct: Some("cat".to_string()),
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let docs = vec![
            scored_doc("1", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("2", vec![("other", FieldValue::Text("x".into()))]),
            scored_doc("3", vec![("cat", FieldValue::Text("b".into()))]),
        ];
        let (result, total) = executor.apply_distinct(docs, 100, 1).unwrap();
        let ids: Vec<_> = result.iter().map(|doc| doc.document.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!(total, 3);
    }

    #[test]
    fn distinct_integer_field() {
        let settings = IndexSettings {
            attribute_for_distinct: Some("level".to_string()),
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let docs = vec![
            scored_doc("1", vec![("level", FieldValue::Integer(1))]),
            scored_doc("2", vec![("level", FieldValue::Integer(1))]),
            scored_doc("3", vec![("level", FieldValue::Integer(2))]),
        ];
        let (result, _) = executor.apply_distinct(docs, 100, 1).unwrap();
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn distinct_empty_docs_returns_zero_groups() {
        let settings = IndexSettings {
            attribute_for_distinct: Some("cat".to_string()),
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let (result, total) = executor.apply_distinct(vec![], 100, 1).unwrap();
        assert_eq!(result.len(), 0);
        assert_eq!(total, 0);
    }

    #[test]
    fn distinct_zero_count_passthrough() {
        let settings = IndexSettings {
            attribute_for_distinct: Some("cat".to_string()),
            ..IndexSettings::default()
        };
        let executor = make_executor(Some(settings), None);
        let docs = vec![
            scored_doc("1", vec![("cat", FieldValue::Text("a".into()))]),
            scored_doc("2", vec![("cat", FieldValue::Text("a".into()))]),
        ];
        // distinct_count=0 is handled by the caller (execute_with_facets_and_distinct),
        // but apply_distinct itself would allow 0 per group → nothing passes
        let (result, _) = executor.apply_distinct(docs, 100, 0).unwrap();
        assert_eq!(result.len(), 0);
    }
}
