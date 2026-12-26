//! Stub summary for engine/src/index/manager/search_phases/search_helpers.rs.
use super::super::*;
use super::query_execution::{
    execute_expanded_queries, maybe_cache_facets, resolve_total_hits, route_execution,
    ExpandedQueryExecutionContext, FacetResultCache, PreparedSearchFilters, TagRouteRequest,
};
use super::{
    apply_rule_effects, count_ordinary_rule_effects, sort_with_stage2_ranking, PreprocessedQuery,
    ResolvedSearch, RuleCountContext, RuleEffectsContext, RuleEffectsResult,
};
use crate::index::manager::ranking::LOW_HIT_WINDOW;
use crate::index::FacetCacheKey;

pub(super) struct ZeroLimitSearchContext<'a> {
    pub effective_sort: Option<&'a Sort>,
    pub facets: Option<&'a [crate::types::FacetRequest]>,
    pub max_values_per_facet: Option<usize>,
    pub facet_cache_key: Option<&'a FacetCacheKey>,
    pub facet_result: Option<FacetResultCache>,
    pub effective_around_lat_lng: Option<String>,
    pub effective_around_radius: Option<serde_json::Value>,
    /// Distinct, passed on only when exactly 1: the count is then of groups.
    pub distinct: Option<u32>,
}

pub(super) struct RankedSearchContext<'a, 'b> {
    pub opts: &'a SearchOptions<'b>,
    pub geo: Option<&'a crate::query::geo::GeoParams>,
    pub effective_sort: Option<&'a Sort>,
    pub facets: Option<&'a [crate::types::FacetRequest]>,
    pub distinct: Option<u32>,
    pub max_values_per_facet: Option<usize>,
    pub query_text: &'a str,
    pub facet_cache_key: Option<&'a FacetCacheKey>,
    pub facet_result: Option<FacetResultCache>,
    /// The routed search's own cached counts (`FacetCacheKey::tagged`).
    pub tagged_facet_result: Option<FacetResultCache>,
    pub effective_limit: usize,
    pub allow_split_alternatives: bool,
}

pub(super) struct RankedSearchOutput {
    pub tag_report: Option<crate::types::TagReport>,
    pub ruled_result: RuleEffectsResult,
    pub exhaustive_nb_hits: bool,
    pub geo: Option<crate::query::geo::GeoSearchInfo>,
    pub facet_result: Option<FacetResultCache>,
}

/// TODO: Document build_search_parser.
pub(super) fn build_search_parser(
    resolved: &ResolvedSearch,
    preprocessed: &PreprocessedQuery,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) -> QueryParser {
    let SearchOptions {
        typo_tolerance: typo_tolerance_override,
        advanced_syntax: advanced_syntax_override,
        advanced_syntax_features: advanced_syntax_features_override,
        all_query_words_optional,
        ..
    } = *opts;
    let settings = &resolved.settings;
    let typo_enabled = typo_tolerance_override.unwrap_or(true);
    let min_word_1_typo = settings
        .as_ref()
        .map(|s| s.min_word_size_for_1_typo as usize)
        .unwrap_or(4);
    let min_word_2_typos = settings
        .as_ref()
        .map(|s| s.min_word_size_for_2_typos as usize)
        .unwrap_or(8);
    let disable_typo_words = settings
        .as_ref()
        .and_then(|s| s.disable_typo_tolerance_on_words.as_deref())
        .unwrap_or(&[]);
    let disable_typo_attrs = settings
        .as_ref()
        .and_then(|s| s.disable_typo_tolerance_on_attributes.as_deref())
        .unwrap_or(&[]);
    let adv_syntax = advanced_syntax_override.unwrap_or(false);
    let stemmer_lang = settings.as_ref().and_then(|s| {
        let cjk = crate::index::Index::needs_cjk_tokenizer(&s.index_languages);
        if cjk {
            None
        } else {
            crate::index::Index::stemmer_language_for_index(&s.index_languages)
        }
    });
    let parser = QueryParser::new_with_weights(
        &prepared.schema,
        vec![prepared.json_search_field],
        prepared.field_weights.clone(),
        prepared.searchable_paths.clone(),
    )
    .with_exact_field(prepared.json_exact_field)
    .with_indexed_separators(
        settings
            .as_ref()
            .map(|s| s.separators_to_index.chars().collect())
            .unwrap_or_default(),
    )
    .with_query_type(preprocessed.query_type.as_str())
    .with_typo_tolerance(typo_enabled)
    .with_disabled_typo_words(disable_typo_words.to_vec())
    .with_disabled_typo_attrs(disable_typo_attrs.to_vec())
    .with_keep_diacritics_on_characters(
        settings
            .as_ref()
            .map(|s| s.keep_diacritics_on_characters.as_str())
            .unwrap_or(""),
    )
    .with_custom_normalization(preprocessed.custom_normalization.clone())
    .with_min_word_size_for_1_typo(min_word_1_typo)
    .with_min_word_size_for_2_typos(min_word_2_typos)
    .with_advanced_syntax(adv_syntax)
    .with_all_optional(all_query_words_optional)
    .with_variant_optional_words(
        opts.variant_optional_words
            || settings
                .as_ref()
                .is_some_and(|s| !s.optional_words.is_empty()),
    )
    .with_variant_early_stop_disabled(opts.disable_variant_early_stop)
    .with_plural_map(preprocessed.plural_map.clone())
    .with_stemmer_language(stemmer_lang);
    if let Some(features) = advanced_syntax_features_override {
        parser.with_advanced_syntax_features(features.to_vec())
    } else if let Some(settings) = settings {
        if let Some(features) = &settings.advanced_syntax_features {
            parser.with_advanced_syntax_features(features.clone())
        } else {
            parser
        }
    } else {
        parser
    }
}

/// TODO: Document execute_zero_limit_search.
pub(super) fn execute_zero_limit_search(
    manager: &IndexManager,
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    preprocessed: &PreprocessedQuery,
    opts: &SearchOptions<'_>,
    parser: &QueryParser,
    context: ZeroLimitSearchContext<'_>,
) -> Result<SearchResult> {
    let (
        (total, facets_map, facets_stats, exhaustive_facet_values, exhaustive_facets_count),
        exhaustive_nb_hits,
        tag_report,
    ) = match context.facet_result {
        // The facet cache is never consulted when distinct is set.
        Some(cached) => (cached, true, None),
        None => execute_uncached_zero_limit_search(
            manager,
            resolved,
            prepared,
            preprocessed,
            opts,
            parser,
            &context,
        )?,
    };

    Ok(SearchResult {
        effective_enable_synonyms: prepared.effective_enable_synonyms,
        tag_report,
        documents: Vec::new(),
        total,
        facets: facets_map,
        facets_stats,
        user_data: Vec::new(),
        applied_rules: Vec::new(),
        parsed_query: prepared.parsed_query.clone(),
        exhaustive_facet_values,
        exhaustive_facets_count,
        exhaustive_rules_match: true,
        query_after_removal: None,
        rendering_content: None,
        geo: None,
        effective_around_lat_lng: context.effective_around_lat_lng,
        effective_around_radius: context.effective_around_radius,
        exhaustive_nb_hits,
    })
}

fn execute_uncached_zero_limit_search(
    manager: &IndexManager,
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    preprocessed: &PreprocessedQuery,
    opts: &SearchOptions<'_>,
    parser: &QueryParser,
    context: &ZeroLimitSearchContext<'_>,
) -> Result<(FacetResultCache, bool, Option<crate::types::TagReport>)> {
    let plan = (matches!(context.effective_sort, None | Some(Sort::ByRelevance))
        && context.facets.is_none_or(|facets| facets.is_empty())
        && context.distinct.is_none_or(|count| count == 0))
    .then(|| {
        Arc::new(
            GlobalRankingPlan::new(super::ranking_context(
                resolved,
                preprocessed,
                prepared,
                opts,
            ))
            .with_column_cache(Arc::clone(&resolved.index.ranking_columns))
            .rank_wait_from(opts.arrived),
        )
    });
    let routed = route_execution(
        &prepared.expanded_queries,
        &ExpandedQueryExecutionContext {
            global_ranking: plan,
            geo: None,
            rule_count_ids: &[],
            manager,
            index: &resolved.index,
            searcher: &resolved.searcher,
            settings: &resolved.settings,
            schema: &prepared.schema,
            parser,
            effective_sort: context.effective_sort,
            effective_filter: prepared.effective_params.filter.as_ref(),
            optional_filter_specs: prepared.effective_params.optional_filter_specs.as_deref(),
            facets: context.facets,
            distinct: context.distinct,
            max_values_per_facet: context.max_values_per_facet,
            effective_limit: 0,
            facet_cache_key: context.facet_cache_key,
            tagged_facet_result: None,
            allow_split_alternatives: false,
            query_text: &prepared.query_text_rewritten,
            json_exact_field: prepared.json_exact_field,
            searchable_paths: &prepared.searchable_paths,
            tag_route: TagRouteRequest {
                requires_todays_ranking: opts.requires_todays_ranking,
                rules_shape_results: prepared
                    .rule_effects
                    .as_ref()
                    .is_some_and(rules_shape_results),
                tokenization_changed: tokenization_changed(resolved, preprocessed),
                fan_out: opts.tag_fan_out,
            },
        },
    )?;
    let parsed = if let Some(routed) = &routed {
        routed.query()
    } else {
        // The exact fallback unions synonym alternatives, counting each record once.
        let mut variants = prepared
            .expanded_queries
            .iter()
            .map(|text| parser.parse(&crate::types::Query { text: text.clone() }))
            .collect::<Result<Vec<_>>>()?;
        if variants.len() == 1 {
            variants.pop().unwrap()
        } else {
            Box::new(tantivy::query::BooleanQuery::union(variants))
        }
    };
    let executor = QueryExecutor::new(resolved.index.converter(), prepared.schema.clone())
        .with_tagged(routed.clone())
        .with_settings(resolved.settings.clone())
        .with_query(prepared.query_text_rewritten.clone())
        .with_max_values_per_facet(context.max_values_per_facet);
    let result = executor.execute_with_facets(
        &resolved.searcher,
        parsed,
        prepared.effective_params.filter.as_ref(),
        &crate::query::executor::FacetSearchParams {
            sort: None,
            limit: 0,
            offset: 0,
            has_text_query: !prepared.query_text_rewritten.trim().is_empty(),
            facet_requests: context.facets,
            distinct_count: context.distinct.filter(|distinct| *distinct == 1),
        },
    )?;

    if context.facets.is_some() {
        maybe_cache_facets(
            manager,
            context.facet_cache_key,
            result.total,
            &result.facets,
            &result.facets_stats,
            result.exhaustive_facet_values,
            result.exhaustive_facets_count,
        );
    }

    let tag_report = routed.map(|routed| {
        let report = routed.report();
        manager.tag_budget.note_execution(&report);
        crate::types::TagReport {
            executions: vec![report],
        }
    });
    Ok((
        (
            result.total,
            result.facets,
            result.facets_stats,
            result.exhaustive_facet_values,
            result.exhaustive_facets_count,
        ),
        result.exhaustive_nb_hits,
        tag_report,
    ))
}

/// TODO: Document execute_ranked_search.
pub(super) fn execute_ranked_search(
    manager: &IndexManager,
    resolved: &ResolvedSearch,
    preprocessed: &PreprocessedQuery,
    prepared: &PreparedSearchFilters,
    parser: &QueryParser,
    context: RankedSearchContext<'_, '_>,
) -> Result<RankedSearchOutput> {
    let count_rules = count_ordinary_rule_effects(resolved, prepared, context.distinct);
    let rule_count_ids: Vec<String> = prepared
        .rule_effects
        .as_ref()
        .filter(|_| count_rules)
        .into_iter()
        .flat_map(|effects| {
            effects
                .hidden
                .iter()
                .chain(effects.pins.iter().map(|(id, _)| id))
        })
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let global_ranking = if matches!(context.effective_sort, None | Some(Sort::ByRelevance)) {
        Some(Arc::new(
            GlobalRankingPlan::new(super::ranking_context(
                resolved,
                preprocessed,
                prepared,
                context.opts,
            ))
            .with_geo(context.geo.cloned())
            .with_column_cache(Arc::clone(&resolved.index.ranking_columns))
            .rank_wait_from(context.opts.arrived),
        ))
    } else {
        None
    };
    let (mut all_results, query_counts, facet_result, geo, tag_report) = execute_expanded_queries(
        prepared.expanded_queries.clone(),
        context.facet_result,
        &ExpandedQueryExecutionContext {
            global_ranking: global_ranking.clone(),
            geo: context.geo.cloned(),
            rule_count_ids: &rule_count_ids,
            manager,
            index: &resolved.index,
            searcher: &resolved.searcher,
            settings: &resolved.settings,
            schema: &prepared.schema,
            parser,
            effective_sort: context.effective_sort,
            effective_filter: prepared.effective_params.filter.as_ref(),
            optional_filter_specs: prepared.effective_params.optional_filter_specs.as_deref(),
            facets: context.facets,
            distinct: context.distinct,
            max_values_per_facet: context.max_values_per_facet,
            effective_limit: context.effective_limit,
            facet_cache_key: context.facet_cache_key,
            tagged_facet_result: context.tagged_facet_result.as_ref(),
            allow_split_alternatives: context.allow_split_alternatives,
            query_text: context.query_text,
            json_exact_field: prepared.json_exact_field,
            searchable_paths: &prepared.searchable_paths,
            tag_route: TagRouteRequest {
                requires_todays_ranking: context.opts.requires_todays_ranking,
                rules_shape_results: prepared
                    .rule_effects
                    .as_ref()
                    .is_some_and(rules_shape_results),
                tokenization_changed: tokenization_changed(resolved, preprocessed),
                fan_out: context.opts.tag_fan_out,
            },
        },
    )?;

    if global_ranking.is_none() {
        sort_with_stage2_ranking(
            &mut all_results,
            context.effective_sort,
            resolved,
            preprocessed,
            prepared,
            context.opts,
        );
    }

    let query_totals: Vec<_> = query_counts.iter().map(|query| query.total).collect();
    let exhaustive_nb_hits = query_counts.iter().all(|query| query.exhaustive);
    let total = resolve_total_hits(&query_totals, all_results.len(), context.effective_limit);
    let ruled_result = apply_rule_effects(
        all_results,
        total,
        resolved,
        prepared,
        context.query_text,
        context.max_values_per_facet,
        RuleEffectsContext {
            forced_filter: context.opts.forced_filter,
            geo: geo.as_ref(),
            counts: count_rules.then_some(RuleCountContext {
                queries: &query_counts,
                effective_limit: context.effective_limit,
            }),
        },
    )?;

    Ok(RankedSearchOutput {
        tag_report,
        geo,
        ruled_result,
        exhaustive_nb_hits,
        facet_result,
    })
}

/// R21: a rule that pins, hides, rewrites the query or restricts attributes.
fn rules_shape_results(effects: &crate::index::rules::RuleEffects) -> bool {
    !effects.pins.is_empty()
        || !effects.hidden.is_empty()
        || effects.rewritten_query.is_some()
        || effects.query_edits.is_some()
        || effects.restrict_searchable_attributes.is_some()
}

/// R18, the parts the parser cannot see: camelCase or decompounded
/// attributes, or a query that decompounds.
fn tokenization_changed(resolved: &ResolvedSearch, preprocessed: &PreprocessedQuery) -> bool {
    let settings = resolved.settings.as_deref();
    let attributes = settings.is_some_and(|s| {
        !s.camel_case_attributes.is_empty()
            || s.decompounded_attributes
                .as_ref()
                .is_some_and(|attributes| !attributes.is_empty())
    });
    #[cfg(feature = "decompound")]
    let query = preprocessed.decompound_enabled && !preprocessed.decompound_langs.is_empty();
    #[cfg(not(feature = "decompound"))]
    let query = {
        let _ = preprocessed;
        false
    };
    attributes || query
}

/// Retention and pagination capacity. Configured global ranking evaluates every
/// match before retaining this many hits; this is not its candidate sample.
pub(super) fn build_execution_limits(
    prepared: &PreparedSearchFilters,
    preprocessed: &PreprocessedQuery,
) -> (usize, bool) {
    let hidden_window_padding = prepared
        .rule_effects
        .as_ref()
        .map(|effects| effects.hidden.iter().collect::<HashSet<_>>().len())
        .unwrap_or(0);
    let effective_limit = prepared
        .effective_params
        .limit
        .saturating_add(prepared.effective_params.offset)
        .saturating_add(hidden_window_padding)
        .max(LOW_HIT_WINDOW);
    #[cfg(feature = "decompound")]
    let allow_split_alternatives =
        preprocessed.decompound_enabled || preprocessed.decompound_langs.is_empty();
    #[cfg(not(feature = "decompound"))]
    let allow_split_alternatives = true;
    #[cfg(not(feature = "decompound"))]
    let _ = preprocessed;

    (effective_limit, allow_split_alternatives)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const METRICS_TENANT_ID: &str = "tenant_zero_limit_metrics";

    /// TODO: Document prepared_filters_with_window.
    fn prepared_filters_with_window(limit: usize, offset: usize) -> PreparedSearchFilters {
        let mut schema_builder = tantivy::schema::Schema::builder();
        let json_search_field =
            schema_builder.add_text_field("_json_search", tantivy::schema::TEXT);
        let json_exact_field = schema_builder.add_text_field("_json_exact", tantivy::schema::TEXT);
        let schema = schema_builder.build();

        PreparedSearchFilters {
            effective_enable_synonyms: None,
            effective_params: EffectiveSearchParams {
                filter: None,
                limit,
                offset,
                restrict_searchable_attrs: None,
                optional_filter_specs: None,
                sum_or_filters_scores: false,
                exact_on_single_word_query: "attribute".to_string(),
                disable_exact_on_attributes: Vec::new(),
                around_lat_lng: None,
                around_radius: None,
            },
            query_text_rewritten: "pagination".to_string(),
            parsed_query: "pagination".to_string(),
            expanded_queries: vec!["pagination".to_string()],
            searchable_paths: vec!["title".to_string()],
            field_weights: vec![1.0],
            schema,
            json_search_field,
            json_exact_field,
            rule_effects: None,
            synonym_store: None,
        }
    }

    fn preprocessed_query() -> PreprocessedQuery {
        PreprocessedQuery {
            query_text_stopped: "pagination".to_string(),
            plural_map: None,
            custom_normalization: Vec::new(),
            query_type: "prefixLast".to_string(),
            effective_exact_on_single_word_query: "attribute".to_string(),
            effective_disable_exact_on_attributes: Vec::new(),
            #[cfg(feature = "decompound")]
            decompound_enabled: false,
            #[cfg(feature = "decompound")]
            decompound_langs: Vec::new(),
        }
    }

    fn metrics_document(id: &str, title: &str, brand: &str) -> crate::types::Document {
        crate::types::Document {
            id: id.to_string(),
            fields: HashMap::from([
                (
                    "title".to_string(),
                    crate::types::FieldValue::Text(title.to_string()),
                ),
                (
                    "brand".to_string(),
                    crate::types::FieldValue::Text(brand.to_string()),
                ),
            ]),
        }
    }

    async fn build_zero_limit_metrics_manager() -> (TempDir, Arc<IndexManager>, IndexSettings) {
        let temp_dir = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp_dir.path());
        manager.create_tenant(METRICS_TENANT_ID).unwrap();
        let settings = IndexSettings {
            attributes_for_faceting: vec!["brand".to_string()],
            searchable_attributes: Some(vec!["title".to_string()]),
            ..IndexSettings::default()
        };
        settings
            .save(
                temp_dir
                    .path()
                    .join(METRICS_TENANT_ID)
                    .join(super::super::config::SETTINGS_FILE),
            )
            .unwrap();
        manager.invalidate_settings_cache(METRICS_TENANT_ID);
        manager
            .add_documents_sync(
                METRICS_TENANT_ID,
                vec![
                    metrics_document("one", "running shoe", "Nike"),
                    metrics_document("two", "trail shoe", "Adidas"),
                ],
            )
            .await
            .unwrap();
        (temp_dir, manager, settings)
    }

    #[test]
    fn build_execution_limits_uses_minimum_candidate_floor_for_stable_pagination() {
        let preprocessed = preprocessed_query();

        let first_page = prepared_filters_with_window(10, 0);
        let later_page = prepared_filters_with_window(10, 20);
        let wider_page = prepared_filters_with_window(40, 20);

        assert_eq!(build_execution_limits(&first_page, &preprocessed).0, 50);
        assert_eq!(build_execution_limits(&later_page, &preprocessed).0, 50);
        assert_eq!(build_execution_limits(&wider_page, &preprocessed).0, 60);
    }

    #[tokio::test]
    async fn zero_limit_production_searches_emit_count_only_query_phase_metrics() {
        let (_temp_dir, manager, settings) = build_zero_limit_metrics_manager().await;

        let (count_result, count_reports) =
            crate::query::executor::capture_query_phase_reports(|| {
                manager.search_with_options(
                    METRICS_TENANT_ID,
                    "shoe",
                    &SearchOptions {
                        limit: 0,
                        settings_override: Some(&settings),
                        ..SearchOptions::default()
                    },
                )
            });
        let count_result = count_result.unwrap();

        assert!(count_result.documents.is_empty());
        assert_eq!(count_result.total, 2);
        assert_eq!(count_reports.len(), 1);
        assert_eq!(count_reports[0].execution_path, "count_only");
        assert_eq!(count_reports[0].matched_docs, 2);
        assert!(count_reports[0].collect_ns > 0);
        assert_eq!(count_reports[0].facet_extract_ns, 0);

        let facet_requests = vec![crate::types::FacetRequest {
            field: "brand".to_string(),
            path: "/brand".to_string(),
            value_query: None,
        }];
        let (facet_result, facet_reports) =
            crate::query::executor::capture_query_phase_reports(|| {
                manager.search_with_options(
                    METRICS_TENANT_ID,
                    "shoe",
                    &SearchOptions {
                        limit: 0,
                        facets: Some(&facet_requests),
                        settings_override: Some(&settings),
                        ..SearchOptions::default()
                    },
                )
            });
        let facet_result = facet_result.unwrap();

        assert!(facet_result.documents.is_empty());
        assert_eq!(facet_result.total, 2);
        assert_eq!(facet_result.facets["brand"].len(), 2);
        assert_eq!(facet_reports.len(), 1);
        assert_eq!(facet_reports[0].execution_path, "count_only");
        assert_eq!(facet_reports[0].matched_docs, 2);
        assert!(facet_reports[0].collect_ns > 0);
        assert!(facet_reports[0].facet_extract_ns > 0);
    }

    #[tokio::test]
    async fn zero_limit_empty_facet_slice_preserves_count_only_result() {
        let (_temp_dir, manager, settings) = build_zero_limit_metrics_manager().await;
        let empty_facet_requests = [];

        let result = manager
            .search_with_options(
                METRICS_TENANT_ID,
                "shoe",
                &SearchOptions {
                    limit: 0,
                    facets: Some(&empty_facet_requests),
                    settings_override: Some(&settings),
                    ..SearchOptions::default()
                },
            )
            .unwrap();

        assert!(result.documents.is_empty());
        assert_eq!(result.total, 2);
        assert!(result.facets.is_empty());
        assert!(result.facets_stats.is_empty());
        assert!(result.exhaustive_facet_values);
    }

    fn assert_production_ranked_report(
        report: crate::query::executor::QueryPhaseReport,
        cold: bool,
    ) {
        assert_eq!(report.execution_path, "relevance");
        assert_eq!(report.matched_docs, 2);
        assert_eq!(report.visited_segments, 1);
        assert_eq!(report.candidates_collected, 2);
        assert!(report.prepare_ns > 0);
        assert!(report.rank_ns > 0);
        assert_eq!(report.cold, cold);
        // Validate the reported residual, not a residual derived and added back
        // locally. Component timing budgets remain in executor::metrics_tests;
        // this cold integration query verifies accounting and phase participation.
        crate::query::executor::assert_phase_reconciliation(
            "production-ranked",
            report,
            true,
            false,
        );
    }

    fn captured_hosted_report() -> crate::query::executor::QueryPhaseReport {
        // Public Nightly 46994418873: phases and residual reconcile exactly,
        // despite exceeding the separate component timing allowance.
        crate::query::executor::QueryPhaseReport {
            prepare_ns: 3_425_095,
            collect_ns: 82_592_832,
            rank_ns: 23_128_952,
            fetch_ns: 26_610,
            facet_extract_ns: 0,
            unattributed_ns: 10_272_020,
            total_ns: 119_445_509,
            matched_docs: 2,
            visited_segments: 1,
            candidates_collected: 2,
            facet_cardinality: 0,
            cold: true,
            execution_path: "relevance",
            // The captured run recorded prepare, collect, rank and fetch
            // (bits 0-3, in `QueryPhase` order); facets were not requested.
            observed_phases: 0b1111,
            ranking_route: "fast",
        }
    }

    #[test]
    fn production_phase_reconciliation_accepts_the_captured_hosted_report() {
        assert_production_ranked_report(captured_hosted_report(), true);
    }

    #[test]
    #[should_panic(expected = "production-ranked: residual")]
    fn production_phase_reconciliation_rejects_an_incorrect_reported_residual() {
        let mut report = captured_hosted_report();
        report.total_ns =
            report.prepare_ns + report.collect_ns + report.rank_ns + report.fetch_ns + 1_000_000;
        report.unattributed_ns = 0;
        assert_production_ranked_report(report, true);
    }

    fn assert_production_ranked_budget(reports: &[crate::query::executor::QueryPhaseReport]) {
        assert_eq!(reports.len(), 5);
        assert!(reports.iter().all(|report| report.total_ns > 0));
        // A pause can add time outside a phase. Every query still validates
        // effects and accounting; persistent untimed work remains in all five.
        let report = reports
            .iter()
            .min_by(|a, b| {
                (u128::from(a.unattributed_ns) * u128::from(b.total_ns))
                    .cmp(&(u128::from(b.unattributed_ns) * u128::from(a.total_ns)))
            })
            .unwrap();
        let residual_budget_ns = 2_000_000_u64.max(report.total_ns / 20);
        assert!(
            report.unattributed_ns <= residual_budget_ns,
            "production ranked-search unattributed {}ns exceeds {}ns for report {report:?}",
            report.unattributed_ns,
            residual_budget_ns,
        );
    }

    #[test]
    fn production_phase_budget_keeps_a_low_residual_observation() {
        let noisy = captured_hosted_report();
        let mut quiet = noisy;
        quiet.unattributed_ns = 1_000_000;
        quiet.total_ns = noisy.total_ns - noisy.unattributed_ns + quiet.unattributed_ns;
        assert_production_ranked_budget(&[noisy, noisy, quiet, noisy, noisy]);
    }

    #[test]
    #[should_panic(expected = "production ranked-search unattributed")]
    fn production_phase_budget_rejects_persistent_unattributed_work() {
        assert_production_ranked_budget(&[captured_hosted_report(); 5]);
    }

    #[tokio::test]
    async fn production_ranked_search_phase_report_reconciles_short_query() {
        const OPTIONAL_FILTER_COUNT: usize = 20_000;

        let (_temp_dir, manager, settings) = build_zero_limit_metrics_manager().await;
        let optional_filter_groups = (0..OPTIONAL_FILTER_COUNT)
            .map(|index| vec![("brand".to_string(), format!("missing_{index}"), 1.0)])
            .collect::<Vec<_>>();

        let mut observations = Vec::with_capacity(5);
        for observation in 0..5 {
            let (result, reports) = crate::query::executor::capture_query_phase_reports(|| {
                manager.search_with_options(
                    METRICS_TENANT_ID,
                    "sh",
                    &SearchOptions {
                        limit: 2,
                        optional_filter_specs: Some(&optional_filter_groups),
                        settings_override: Some(&settings),
                        ..SearchOptions::default()
                    },
                )
            });
            let result = result.unwrap();

            assert_eq!(result.total, 2);
            let mut ids = result
                .documents
                .iter()
                .map(|hit| hit.document.id.as_str())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, ["one", "two"]);
            assert_eq!(reports.len(), 1);
            let report = reports[0];
            assert_production_ranked_report(report, observation == 0);
            observations.push(report);
        }
        // Keep the original production-query attribution budget. Only the
        // least residual/total observation judges scheduler-added time.
        assert_production_ranked_budget(&observations);
    }
}
