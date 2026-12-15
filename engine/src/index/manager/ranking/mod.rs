mod collector;
mod comparison;
mod complex_text;
pub(crate) mod count_rank;
#[cfg(test)]
mod count_rank_tests;
mod criteria;
mod fast;
mod fast_filters;
mod fast_text;
mod prepared;
mod route;
pub(crate) use fast::FastRankingComputer;
pub(crate) use prepared::RankingColumnsCache;
pub use prepared::UnbuiltRanks;
pub(crate) use route::{ranking_route, Route, RouteRequest};
#[cfg(test)]
mod background_build_tests;
#[cfg(test)]
mod facet_table_tests;
#[cfg(test)]
mod object_id_tests;
#[cfg(test)]
mod performance_tests;
#[cfg(test)]
mod route_matrix_tests;
#[cfg(test)]
mod static_ranks_tests;
#[cfg(test)]
mod tagged_parity_tests;
mod tagged_proximity;
pub(crate) mod tagged_route;
#[cfg(test)]
mod tagged_route_tests;
pub(crate) mod tagged_word;
#[cfg(test)]
mod tagged_words_tests;
#[cfg(test)]
mod text_rank_bench;
mod walk;
#[cfg(test)]
mod walk_tests;
pub(crate) use collector::{GlobalRankingCollector, RankingCollectionMode};

pub(super) use comparison::*;
pub(super) use criteria::*;

use super::*;
use crate::index::settings::{configured_searchable_attributes, resolve_searchable_attribute};
use crate::index::DEFAULT_RELEVANCY_STRICTNESS;

pub(super) struct RankedDoc {
    geo_distance: u64,
    typo_bucket: u8,
    proximity_bucket: u8,
    exact_vs_prefix: u8,
    best_attribute_index: usize,
    tuned_score: f32,
    optional_filter_score: f32,
    words_matched: usize,
    custom_values: Vec<RankingSortValue>,
    modifier_values: Vec<RankingSortValue>,
    doc_id: String,
    doc_len_tokens: usize,
    doc: ScoredDocument,
}

/// Compare the configured formula in order, including numeric field modifiers
/// and the custom criterion at their actual positions.
fn compare_ranking_formula(
    a: &RankedDoc,
    b: &RankedDoc,
    ranking_criteria: &[RankingCriterion],
    all_query_words_optional: bool,
    custom_specs: &[CustomRankingSpec],
) -> Ordering {
    let mut field_index = 0;
    for criterion in ranking_criteria {
        let comparison = match criterion {
            RankingCriterion::Typo => a.typo_bucket.cmp(&b.typo_bucket),
            RankingCriterion::Geo => a.geo_distance.cmp(&b.geo_distance),
            RankingCriterion::Words => {
                if all_query_words_optional {
                    b.words_matched.cmp(&a.words_matched)
                } else {
                    Ordering::Equal
                }
            }
            RankingCriterion::Filters => b
                .optional_filter_score
                .partial_cmp(&a.optional_filter_score)
                .unwrap_or(Ordering::Equal),
            RankingCriterion::Proximity => a.proximity_bucket.cmp(&b.proximity_bucket),
            RankingCriterion::Attribute => a.best_attribute_index.cmp(&b.best_attribute_index),
            RankingCriterion::Exact => a.exact_vs_prefix.cmp(&b.exact_vs_prefix),
            RankingCriterion::Custom => {
                compare_custom_values(&a.custom_values, &b.custom_values, custom_specs)
            }
            RankingCriterion::Field(spec) => {
                let comparison = compare_ordered_ranking_value(
                    &a.modifier_values[field_index],
                    &b.modifier_values[field_index],
                    spec.asc,
                );
                field_index += 1;
                comparison
            }
        };

        if comparison != Ordering::Equal {
            return comparison;
        }
    }

    Ordering::Equal
}

pub(super) fn count_matched_query_words(query_terms: &[String], doc_tokens: &[String]) -> usize {
    if query_terms.is_empty() || doc_tokens.is_empty() {
        return 0;
    }

    let normalized_doc_tokens: HashSet<&str> =
        doc_tokens.iter().map(|token| token.as_str()).collect();
    let mut unique_terms = HashSet::new();
    query_terms
        .iter()
        .filter(|term| unique_terms.insert(term.as_str()))
        .filter(|term| normalized_doc_tokens.contains(term.as_str()))
        .count()
}

/// Compute the proximity score for a document given query terms and per-attribute tokens.
///
/// Algolia proximity: for each pair of adjacent query terms (term_i, term_{i+1}),
/// find the minimum positional distance within any single attribute, clamp to at
/// least `min_proximity`, then sum across all adjacent pairs.
/// Single-term queries return 0. Lower is better.
pub(super) fn compute_proximity_score(
    query_terms: &[String],
    tokens_by_path: &[(usize, Vec<String>)],
    prefix_eligible: &[bool],
    min_proximity: u32,
    _unordered_path_indexes: &HashSet<usize>,
) -> u32 {
    if query_terms.len() <= 1 {
        return 0;
    }

    let mut total: u32 = 0;

    for pair_idx in 0..query_terms.len() - 1 {
        let term_a = &query_terms[pair_idx];
        let term_b = &query_terms[pair_idx + 1];
        let b_is_prefix = prefix_eligible.get(pair_idx + 1).copied().unwrap_or(false);
        let a_is_prefix = prefix_eligible.get(pair_idx).copied().unwrap_or(false);
        let mut best_pair_distance: u32 = u32::MAX;

        for (_, tokens) in tokens_by_path {
            let positions_a = find_term_positions(tokens, term_a.as_str(), a_is_prefix);
            let positions_b = find_term_positions(tokens, term_b.as_str(), b_is_prefix);
            let pair_distance = min_distance_sorted(&positions_a, &positions_b);
            if pair_distance == u32::MAX {
                continue;
            }
            // unordered affects attribute-position ranking, not proximity.
            best_pair_distance = best_pair_distance.min(pair_distance);

            if best_pair_distance == min_proximity {
                break; // Can't do better across attributes either
            }
        }

        // Sentinel: if no attribute had both terms, use a large distance
        if best_pair_distance == u32::MAX {
            best_pair_distance = 100;
        }

        // Clamp per-pair distance to at least min_proximity
        best_pair_distance = best_pair_distance.max(min_proximity);

        total = total.saturating_add(best_pair_distance);
    }

    total
}

/// Prepared once per search; shared by every segment's bounded collector.
pub(crate) struct GlobalRankingPlan {
    geo: Option<crate::query::geo::GeoParams>,
    pagination_limit: usize,
    query_terms: Vec<String>,
    ranking_criteria: Vec<RankingCriterion>,
    attribute_criterion_enabled: bool,
    custom_specs: Vec<CustomRankingSpec>,
    prefix_eligible: Vec<bool>,
    effective_min_proximity: u32,
    min_word_size_for_1_typo: usize,
    min_word_size_for_2_typos: usize,
    attribute_criteria_computed_by_min_proximity: bool,
    attribute_configs: Vec<Option<(usize, bool)>>,
    unordered_path_indexes: HashSet<usize>,
    term_alternatives: TermAlternatives,
    searchable_paths: Vec<String>,
    keep_diacritics_on_characters: String,
    custom_normalization: Vec<(char, String)>,
    camel_case_attributes: Vec<String>,
    exact_on_single_word_query: String,
    disable_exact_on_attributes: Vec<String>,
    optional_filter_groups: Option<Vec<Vec<(String, String, f32)>>>,
    sum_or_filters_scores: bool,
    all_query_words_optional: bool,
    strictness: u32,
    column_cache: Option<Arc<RankingColumnsCache>>,
    /// Until when this search waits for a running rank build of a segment
    /// it needs (`RankingColumnsCache::lookup`); `None` never waits.
    rank_wait_until: Option<std::time::Instant>,
}

/// The retained window used to decide low-hit expansions. Samples need at
/// least this many matches even when an index allows fewer paginated hits.
pub(super) const LOW_HIT_WINDOW: usize = 50;

/// How long a search waits for a running rank build before it
/// takes the exact ranker. Algolia's Node client gives up on a host after 2 s
/// without response headers; the fast search and its reply fit in the rest.
pub(crate) const RANK_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

impl GlobalRankingPlan {
    pub(crate) fn enabled(settings: Option<&IndexSettings>) -> bool {
        settings
            .and_then(|s| s.custom_ranking.as_ref())
            .is_some_and(|s| !s.is_empty())
            || settings
                .and_then(|s| s.ranking.as_ref())
                .is_some_and(|criteria| {
                    criteria
                        .iter()
                        .any(|c| crate::index::settings::parse_custom_ranking_token(c).is_some())
                })
    }

    pub(in crate::index::manager) fn new(params: Stage2RankingContext<'_>) -> Self {
        let Stage2RankingContext {
            query_text,
            searchable_paths,
            settings,
            synonym_store,
            plural_map,
            query_type,
            optional_filter_groups,
            sum_or_filters_scores,
            exact_on_single_word_query,
            disable_exact_on_attributes,
            custom_normalization,
            keep_diacritics_on_characters,
            camel_case_attributes,
            all_query_words_optional,
            relevancy_strictness,
            min_proximity,
        } = params;

        let query_terms = tokenize_for_typo_bucket(
            query_text,
            keep_diacritics_on_characters,
            custom_normalization,
        );
        let ranking_criteria = parse_ranking_criteria(settings);
        let attribute_criterion_enabled = ranking_criteria
            .iter()
            .any(|criterion| matches!(criterion, RankingCriterion::Attribute));
        let custom_specs = parse_custom_ranking_specs(settings);
        let prefix_eligible = compute_prefix_eligible(query_type, query_terms.len(), query_text);
        let effective_min_proximity = min_proximity
            .or(settings.and_then(|s| s.min_proximity))
            .unwrap_or(1);
        let min_word_size_for_1_typo = settings
            .map(|s| s.min_word_size_for_1_typo as usize)
            .unwrap_or(4);
        let min_word_size_for_2_typos = settings
            .map(|s| s.min_word_size_for_2_typos as usize)
            .unwrap_or(8);
        let attribute_criteria_computed_by_min_proximity = settings
            .and_then(|s| s.attribute_criteria_computed_by_min_proximity)
            .unwrap_or(false);
        let configured = settings
            .and_then(|s| s.searchable_attributes.as_ref())
            .map(|attrs| configured_searchable_attributes(attrs))
            .unwrap_or_default();
        let attribute_configs: Vec<_> = searchable_paths
            .iter()
            .map(|path| resolve_searchable_attribute(path, &configured))
            .collect();
        let unordered_path_indexes: HashSet<usize> = attribute_configs
            .iter()
            .enumerate()
            .filter_map(|(idx, config)| {
                config
                    .is_some_and(|(_, unordered)| unordered)
                    .then_some(idx)
            })
            .collect();
        let term_alternatives = build_term_alternatives(
            &query_terms,
            settings
                .map(|s| s.alternatives_as_exact.as_slice())
                .unwrap_or(&[]),
            synonym_store,
            plural_map,
        );

        Self {
            geo: None,
            pagination_limit: settings.map_or(1000, |s| s.pagination_limited_to as usize),
            column_cache: None,
            rank_wait_until: None,
            query_terms,
            ranking_criteria,
            attribute_criterion_enabled,
            custom_specs,
            prefix_eligible,
            effective_min_proximity,
            min_word_size_for_1_typo,
            min_word_size_for_2_typos,
            attribute_criteria_computed_by_min_proximity,
            attribute_configs,
            unordered_path_indexes,
            term_alternatives,
            searchable_paths: searchable_paths.to_vec(),
            keep_diacritics_on_characters: keep_diacritics_on_characters.to_string(),
            custom_normalization: custom_normalization.to_vec(),
            camel_case_attributes: camel_case_attributes.to_vec(),
            exact_on_single_word_query: exact_on_single_word_query.to_string(),
            disable_exact_on_attributes: disable_exact_on_attributes.to_vec(),
            optional_filter_groups: optional_filter_groups.map(<[_]>::to_vec),
            sum_or_filters_scores,
            all_query_words_optional,
            strictness: relevancy_strictness.unwrap_or(DEFAULT_RELEVANCY_STRICTNESS),
        }
    }

    pub(crate) fn with_column_cache(mut self, cache: Arc<RankingColumnsCache>) -> Self {
        self.column_cache = Some(cache);
        self
    }

    /// One deadline per customer request, counted from its arrival: every
    /// search it runs (word-removal retries, batch queries, interleaving)
    /// shares it, so together they wait at most `RANK_WAIT`.
    pub(crate) fn rank_wait_from(mut self, arrived: Option<std::time::Instant>) -> Self {
        self.rank_wait_until = arrived.map(|arrived| arrived + RANK_WAIT);
        self
    }

    pub(crate) fn basic(query: &str, paths: &[String], settings: Option<&IndexSettings>) -> Self {
        Self::new(Stage2RankingContext {
            query_text: query,
            searchable_paths: paths,
            settings,
            synonym_store: None,
            plural_map: None,
            query_type: "prefixLast",
            optional_filter_groups: None,
            sum_or_filters_scores: false,
            exact_on_single_word_query: "attribute",
            disable_exact_on_attributes: &[],
            custom_normalization: &[],
            keep_diacritics_on_characters: settings
                .map(|s| s.keep_diacritics_on_characters.as_str())
                .unwrap_or(""),
            camel_case_attributes: settings
                .map(|s| s.camel_case_attributes.as_slice())
                .unwrap_or(&[]),
            all_query_words_optional: false,
            relevancy_strictness: None,
            min_proximity: None,
        })
    }

    pub(crate) fn with_geo(mut self, geo: Option<crate::query::geo::GeoParams>) -> Self {
        self.geo = geo;
        self
    }

    fn key(&self, doc: ScoredDocument) -> RankedDoc {
        self.key_with_geo(doc, None)
    }

    fn key_with_geo(
        &self,
        doc: ScoredDocument,
        selected: Option<crate::query::executor::SelectedGeo>,
    ) -> RankedDoc {
        let query_terms = &self.query_terms;
        let searchable_paths = self.searchable_paths.as_slice();
        let keep_diacritics_on_characters = self.keep_diacritics_on_characters.as_str();
        let custom_normalization = self.custom_normalization.as_slice();
        let camel_case_attributes = self.camel_case_attributes.as_slice();
        let prefix_eligible = &self.prefix_eligible;
        let min_word_size_for_1_typo = self.min_word_size_for_1_typo;
        let min_word_size_for_2_typos = self.min_word_size_for_2_typos;
        let term_alternatives = &self.term_alternatives;
        let exact_on_single_word_query = self.exact_on_single_word_query.as_str();
        let disable_exact_on_attributes = self.disable_exact_on_attributes.as_slice();
        let attribute_criterion_enabled = self.attribute_criterion_enabled;
        let attribute_configs = &self.attribute_configs;
        let attribute_criteria_computed_by_min_proximity =
            self.attribute_criteria_computed_by_min_proximity;
        let effective_min_proximity = self.effective_min_proximity;
        let unordered_path_indexes = &self.unordered_path_indexes;
        let optional_filter_groups = self.optional_filter_groups.as_deref();
        let sum_or_filters_scores = self.sum_or_filters_scores;
        let all_query_words_optional = self.all_query_words_optional;
        let custom_specs = &self.custom_specs;
        let tokens_by_path = collect_doc_tokens_by_path(
            &doc.document,
            searchable_paths,
            keep_diacritics_on_characters,
            custom_normalization,
            camel_case_attributes,
        );
        let doc_tokens: Vec<String> = tokens_by_path
            .iter()
            .flat_map(|(_, tokens)| tokens.iter().cloned())
            .collect();
        let doc_tokens = if doc_tokens.is_empty() {
            // Fallback: collect from all fields (same as collect_doc_tokens)
            let mut fallback = Vec::new();
            for (path, value) in &doc.document.fields {
                collect_tokens_for_field_value(
                    value,
                    &mut fallback,
                    keep_diacritics_on_characters,
                    custom_normalization,
                    camel_case_attributes,
                    path,
                );
            }
            fallback
        } else {
            doc_tokens
        };
        let typo_bucket = compute_typo_bucket_from_tokens(
            query_terms,
            &doc_tokens,
            prefix_eligible,
            min_word_size_for_1_typo,
            min_word_size_for_2_typos,
        );
        let exact_vs_prefix = compute_exact_vs_prefix_bucket(
            query_terms,
            &tokens_by_path,
            searchable_paths,
            prefix_eligible,
            term_alternatives,
            exact_on_single_word_query,
            disable_exact_on_attributes,
        );
        let best_attribute_index = if attribute_criterion_enabled {
            let path_index = compute_best_attribute_index(
                query_terms,
                &tokens_by_path,
                &AttributeRankingConfig {
                    prefix_eligible,
                    min_word_size_for_1_typo,
                    min_word_size_for_2_typos,
                    attribute_criteria_computed_by_min_proximity,
                    min_proximity: effective_min_proximity,
                    unordered_path_indexes,
                },
            );
            attribute_configs
                .get(path_index)
                .copied()
                .flatten()
                .map(|(rank, _)| rank)
                .unwrap_or(usize::MAX)
        } else {
            0
        };
        let proximity_bucket = compute_proximity_score(
            query_terms,
            &tokens_by_path,
            prefix_eligible,
            effective_min_proximity,
            unordered_path_indexes,
        )
        .min(255) as u8;
        let optional_filter_score = optional_filter_groups
            .map(|groups| {
                compute_optional_filter_score(&doc.document, groups, sum_or_filters_scores)
            })
            .unwrap_or(0.0);
        let words_matched = if all_query_words_optional {
            count_matched_query_words(query_terms, &doc_tokens)
        } else {
            0
        };
        let custom_values = custom_specs
            .iter()
            .map(|spec| extract_custom_ranking_value(&doc.document, &spec.field))
            .collect();
        let doc_id = doc.document.id.clone();
        let modifier_values = self
            .ranking_criteria
            .iter()
            .filter_map(|criterion| match criterion {
                RankingCriterion::Field(spec) => {
                    Some(extract_custom_ranking_value(&doc.document, &spec.field))
                }
                _ => None,
            })
            .collect();
        let doc_len_tokens = doc_tokens.len().max(1);
        let geo_distance = self
            .geo
            .as_ref()
            .and_then(|params| {
                let distance = match selected {
                    Some(selected) => selected.distance.or_else(|| {
                        params.distance_from_center(selected.point.0, selected.point.1)
                    }),
                    None => {
                        let points = crate::query::geo::extract_all_geolocs(
                            doc.document.fields.get("_geoloc"),
                        );
                        let (lat, lng) =
                            crate::query::geo::best_geoloc_for_filter(&points, params)?;
                        params.distance_from_center(lat, lng)
                    }
                };
                distance.map(|distance| {
                    if params.around_precision.fixed.is_none()
                        && params.around_precision.ranges.is_empty()
                    {
                        // Positive f64 bits preserve the existing unbucketed
                        // distance order, including sub-meter differences.
                        distance.to_bits()
                    } else {
                        params.around_precision.bucket_distance(distance)
                    }
                })
            })
            .unwrap_or(0);
        RankedDoc {
            geo_distance,
            typo_bucket,
            proximity_bucket,
            exact_vs_prefix,
            best_attribute_index,
            tuned_score: doc.score,
            optional_filter_score,
            words_matched,
            custom_values,
            modifier_values,
            doc_id,
            doc_len_tokens,
            doc,
        }
    }

    fn compare_formula(&self, a: &RankedDoc, b: &RankedDoc) -> Ordering {
        compare_ranking_formula(
            a,
            b,
            &self.ranking_criteria,
            self.all_query_words_optional,
            &self.custom_specs,
        )
    }

    fn compare_global(&self, a: &RankedDoc, b: &RankedDoc) -> Ordering {
        let custom =
            || compare_custom_values(&a.custom_values, &b.custom_values, &self.custom_specs);
        match self.strictness {
            0 => custom(),
            1..=99 => custom().then_with(|| self.compare_formula(a, b)),
            _ => self.compare_formula(a, b),
        }
        // Match the measured reference's final index order. BM25 must not
        // reorder records after all configured ranking values tie.
        .then_with(|| b.doc_id.cmp(&a.doc_id))
    }

    pub(crate) fn score_threshold_fraction(&self) -> Option<f32> {
        (1..100)
            .contains(&self.strictness)
            .then_some(self.strictness as f32 / 100.0)
    }
}

pub(super) fn sort_results_with_stage2_ranking(
    all_results: &mut Vec<ScoredDocument>,
    params: Stage2RankingContext<'_>,
) {
    if all_results.len() < 2 {
        return;
    }
    let plan = GlobalRankingPlan::new(params);
    let mut keyed_docs: Vec<_> = std::mem::take(all_results)
        .into_iter()
        .map(|d| plan.key(d))
        .collect();
    let avg = keyed_docs
        .iter()
        .map(|d| d.doc_len_tokens as f32)
        .sum::<f32>()
        / keyed_docs.len() as f32;
    for entry in &mut keyed_docs {
        entry.tuned_score =
            tune_bm25_score_for_short_fields(entry.tuned_score, entry.doc_len_tokens, avg);
        entry.doc.score = entry.tuned_score;
    }
    if (1..100).contains(&plan.strictness) {
        if let Some(max) = keyed_docs.iter().map(|d| d.tuned_score).reduce(f32::max) {
            keyed_docs.retain(|d| d.tuned_score >= plan.strictness as f32 / 100.0 * max);
        }
    }
    keyed_docs.sort_by(|a, b| {
        let default = || {
            plan.compare_formula(a, b)
                .then_with(|| {
                    b.tuned_score
                        .partial_cmp(&a.tuned_score)
                        .unwrap_or(Ordering::Equal)
                })
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        };
        match plan.strictness {
            0 => compare_custom_values(&a.custom_values, &b.custom_values, &plan.custom_specs)
                .then_with(|| a.doc_id.cmp(&b.doc_id)),
            1..=99 => compare_custom_values(&a.custom_values, &b.custom_values, &plan.custom_specs)
                .then_with(default),
            _ => default(),
        }
    });
    *all_results = keyed_docs.into_iter().map(|d| d.doc).collect();
}
