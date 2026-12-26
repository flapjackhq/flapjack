//! Stub summary for engine/src/index/manager/search_phases/mod.rs.
use super::*;
use crate::index::settings::{configured_searchable_attributes, resolve_searchable_attribute};
use crate::index::FacetCacheKey;

mod browse;
mod facet_table;
mod plural_expansion;
mod query_execution;
mod rule_counts;
mod search_helpers;

pub use browse::BrowsePage;
#[cfg(feature = "decompound")]
use plural_expansion::apply_decompound;
use plural_expansion::build_plural_map;
#[cfg(test)]
pub(crate) use query_execution::ROUTED_FACET_CACHE_READS;
use query_execution::{FacetResultCache, PreparedSearchFilters};
use rule_counts::RuleCountContext;
use search_helpers::{
    build_execution_limits, build_search_parser, execute_ranked_search, execute_zero_limit_search,
    RankedSearchContext, ZeroLimitSearchContext,
};

/// Resolved index, searcher, and settings for a tenant search.
pub(super) struct ResolvedSearch {
    pub index: Arc<Index>,
    pub searcher: tantivy::Searcher,
    pub settings: Option<Arc<IndexSettings>>,
    pub relevance_config: RelevanceConfig,
}

/// Preprocessed query state produced before the main search loop.
pub(super) struct PreprocessedQuery {
    pub query_text_stopped: String,
    pub plural_map: Option<HashMap<String, Vec<String>>>,
    pub custom_normalization: Vec<(char, String)>,
    pub query_type: String,
    pub effective_exact_on_single_word_query: String,
    pub effective_disable_exact_on_attributes: Vec<String>,
    #[cfg(feature = "decompound")]
    pub decompound_enabled: bool,
    #[cfg(feature = "decompound")]
    pub decompound_langs: Vec<String>,
}

impl super::IndexManager {
    /// Load the tenant index, acquire a searcher, and resolve settings.
    pub(super) fn resolve_search_settings(
        &self,
        tenant_id: &str,
        settings_override: Option<&IndexSettings>,
    ) -> Result<ResolvedSearch> {
        let index = self.get_or_load(tenant_id)?;
        let snapshot = index
            .settings_snapshot_lock
            .read()
            .map_err(|_| FlapjackError::Io("settings snapshot lock poisoned".into()))?;
        let settings = settings_override
            .map(|s| {
                let mut settings = s.clone();
                // Faceting is an indexing setting shared with the physical
                // primary. A virtual sidecar may lag a background rebuild.
                if s.primary.as_deref() == Some(tenant_id) {
                    if let Some(primary) = self.get_settings(tenant_id) {
                        settings.attributes_for_faceting = primary.attributes_for_faceting.clone();
                    }
                }
                Arc::new(settings)
            })
            .or_else(|| self.get_settings(tenant_id));
        // A hold may race the optional settings reads above. Never execute
        // with absent policy after a loaded index became unavailable.
        #[cfg(feature = "s3-snapshots")]
        self.check_ha_read_health(tenant_id)?;
        // New settings are exposed only after their complete reader reload.
        // Capture settings first so a search cannot pair new facets with an old reader.
        let reader = index.reader();
        let searcher = reader.searcher();
        drop(snapshot);
        if let Some(ref s) = settings {
            tracing::debug!("[SEARCH] Loaded settings query_type={}", s.query_type);
        }
        let relevance_config = RelevanceConfig {
            searchable_attributes: settings
                .as_ref()
                .and_then(|s| s.searchable_attributes.clone()),
            attribute_weights: HashMap::new(),
        };
        Ok(ResolvedSearch {
            index,
            searcher,
            settings,
            relevance_config,
        })
    }
}

/// TODO: Document preprocess_query.
pub(super) fn preprocess_query(
    tenant_id: &str,
    settings: &Option<Arc<IndexSettings>>,
    query_text: &str,
    opts: &SearchOptions<'_>,
    dictionary_manager: Option<&crate::dictionaries::manager::DictionarySnapshot>,
) -> PreprocessedQuery {
    let qt = opts
        .query_type
        .unwrap_or_else(|| {
            settings
                .as_ref()
                .map(|s| s.query_type.as_str())
                .unwrap_or("prefixLast")
        })
        .to_string();

    let effective_exact_on_single_word_query = opts
        .exact_on_single_word_query
        .or(settings
            .as_ref()
            .map(|s| s.exact_on_single_word_query.as_str()))
        .unwrap_or("attribute")
        .to_string();

    let effective_disable_exact_on_attributes = opts
        .disable_exact_on_attributes
        .or(settings
            .as_ref()
            .and_then(|s| s.disable_exact_on_attributes.as_deref()))
        .unwrap_or(&[])
        .to_vec();

    let effective_stop_words = opts
        .remove_stop_words
        .or(settings.as_ref().map(|s| &s.remove_stop_words));
    let raw_effective_query_languages = opts
        .query_languages
        .map(|v| v.as_slice())
        .or(settings.as_ref().map(|s| s.query_languages.as_slice()))
        .unwrap_or(&[]);
    let effective_query_languages = normalize_query_languages(raw_effective_query_languages);

    let query_text_stopped = match effective_stop_words {
        Some(sw) => remove_stop_words_with_dictionary_manager(
            query_text,
            sw,
            &qt,
            &effective_query_languages,
            dictionary_manager,
            tenant_id,
        ),
        None => query_text.to_string(),
    };

    let custom_normalization: Vec<(char, String)> = settings
        .as_deref()
        .map(IndexSettings::flatten_custom_normalization)
        .unwrap_or_default();

    let plural_map = build_plural_map(
        tenant_id,
        settings,
        opts.ignore_plurals,
        &effective_query_languages,
        &query_text_stopped,
        dictionary_manager,
    );

    // Decompound processing: split compound words in Germanic languages.
    #[cfg(feature = "decompound")]
    let decompound_keep_diacritics = settings
        .as_ref()
        .map(|s| s.keep_diacritics_on_characters.as_str())
        .unwrap_or("");
    #[cfg(feature = "decompound")]
    let decompound_langs: Vec<String> = effective_query_languages
        .iter()
        .filter(|l| crate::query::decompound::supports_decompound(l))
        .cloned()
        .collect();
    #[cfg(feature = "decompound")]
    let decompound_enabled = opts.decompound_query.unwrap_or(true);
    #[cfg(feature = "decompound")]
    let plural_map = if decompound_enabled && !decompound_langs.is_empty() {
        apply_decompound(
            tenant_id,
            &query_text_stopped,
            plural_map,
            &decompound_langs,
            decompound_keep_diacritics,
            &custom_normalization,
            dictionary_manager,
        )
    } else {
        plural_map
    };
    #[cfg(not(feature = "decompound"))]
    let _ = opts.decompound_query; // suppress unused warning

    PreprocessedQuery {
        query_text_stopped,
        plural_map,
        custom_normalization,
        query_type: qt,
        effective_exact_on_single_word_query,
        effective_disable_exact_on_attributes,
        #[cfg(feature = "decompound")]
        decompound_enabled,
        #[cfg(feature = "decompound")]
        decompound_langs,
    }
}

/// Prepare rule-filter merges, searchable-path weighting, and parser inputs.
pub(super) fn prepare_search_filters(
    manager: &super::IndexManager,
    tenant_id: &str,
    query_text: &str,
    resolved: &ResolvedSearch,
    preprocessed: &PreprocessedQuery,
    opts: &SearchOptions<'_>,
) -> Result<PreparedSearchFilters> {
    let SearchOptions {
        filter,
        limit,
        offset,
        enable_synonyms,
        enable_rules,
        rule_contexts,
        restrict_searchable_attrs,
        optional_filter_specs,
        sum_or_filters_scores,
        secured_hits_per_page_cap,
        ..
    } = *opts;

    let rules_enabled = enable_rules.unwrap_or(true);
    let synonyms_enabled = opts.key_enable_synonyms.or(enable_synonyms).unwrap_or(true);
    let synonym_store = if synonyms_enabled {
        manager.get_synonyms(tenant_id)
    } else {
        None
    };

    let (query_text_rewritten, rule_effects) = if rules_enabled {
        if let Some(store) = manager.get_rules(tenant_id) {
            let effects =
                store.apply_rules(query_text, rule_contexts, filter, synonym_store.as_deref());
            let rewritten = effects
                .rewritten_query
                .clone()
                .unwrap_or_else(|| query_text.to_string());
            (rewritten, Some(effects))
        } else {
            (query_text.to_string(), None)
        }
    } else {
        (query_text.to_string(), None)
    };

    let effective_params = build_effective_search_params(&SearchParamsInput {
        request_filter: filter,
        request_limit: limit,
        request_offset: offset,
        request_restrict_searchable_attrs: restrict_searchable_attrs,
        request_optional_filter_specs: optional_filter_specs,
        sum_or_filters_scores,
        exact_on_single_word_query_override: Some(
            preprocessed.effective_exact_on_single_word_query.as_str(),
        ),
        disable_exact_on_attributes_override: Some(
            preprocessed
                .effective_disable_exact_on_attributes
                .as_slice(),
        ),
        configured_settings: resolved.settings.as_deref(),
        rule_effects: rule_effects.as_ref(),
        hits_per_page_cap: secured_hits_per_page_cap,
    })?;

    let parsed_query = query_text_rewritten.clone();
    let effective_enable_synonyms = opts
        .key_enable_synonyms
        .or(rule_effects
            .as_ref()
            .and_then(|effects| effects.enable_synonyms))
        .or(enable_synonyms);
    let synonym_store = match effective_enable_synonyms {
        Some(false) => None,
        Some(true) if !synonyms_enabled => manager.get_synonyms(tenant_id),
        _ => synonym_store,
    };
    let expanded_queries = if let Some(store) = synonym_store.as_ref() {
        store.expand_query(&query_text_rewritten)
    } else {
        vec![query_text_rewritten.clone()]
    };

    let schema = resolved.index.inner().schema();
    let json_search_field = schema
        .get_field("_json_search")
        .map_err(|_| FlapjackError::FieldNotFound("_json_search".to_string()))?;
    let json_exact_field = schema
        .get_field("_json_exact")
        .map_err(|_| FlapjackError::FieldNotFound("_json_exact".to_string()))?;

    let all_searchable_paths: Vec<String> = resolved.index.searchable_paths();
    let (searchable_paths, field_weights): (Vec<String>, Vec<f32>) =
        build_searchable_paths_with_weights(
            &all_searchable_paths,
            resolved.relevance_config.searchable_attributes.as_deref(),
        );

    let (searchable_paths, field_weights) = apply_restrict_searchable_attrs(
        searchable_paths,
        field_weights,
        effective_params.restrict_searchable_attrs.as_deref(),
    );

    Ok(PreparedSearchFilters {
        effective_enable_synonyms,
        effective_params,
        query_text_rewritten,
        parsed_query,
        expanded_queries,
        searchable_paths,
        field_weights,
        schema,
        json_search_field,
        json_exact_field,
        rule_effects,
        synonym_store,
    })
}

/// TODO: Document execute_search_query.
pub(super) fn execute_search_query(
    manager: &super::IndexManager,
    tenant_id: &str,
    query_text: &str,
    resolved: &ResolvedSearch,
    preprocessed: &PreprocessedQuery,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) -> Result<SearchResult> {
    let SearchOptions {
        sort,
        facets,
        distinct,
        max_values_per_facet,
        ..
    } = *opts;

    let effective_params = &prepared.effective_params;
    let geo = opts.geo.cloned().unwrap_or_default().with_rule_overrides(
        effective_params.around_lat_lng.as_deref(),
        effective_params.around_radius.as_ref(),
    );
    let geo = geo.has_geo_filter().then_some(geo);

    // Empty-query browse defaults to a stable objectID-descending order, but only
    // when settings define neither custom ranking nor an attribute modifier.
    // Configured formulas also order empty-query replica browsing.
    let has_configured_sorting = GlobalRankingPlan::enabled(resolved.settings.as_deref());
    let default_sort_owned = if sort.is_none()
        && geo.is_none()
        && query_text.trim().is_empty()
        && !has_configured_sorting
    {
        Some(Sort::ByField {
            field: "objectID".to_string(),
            order: crate::types::SortOrder::Desc,
        })
    } else {
        None
    };
    let effective_sort: Option<&Sort> = sort.or(default_sort_owned.as_ref());
    let parser = build_search_parser(resolved, preprocessed, prepared, opts);
    let (facet_cache_key, mut facet_result) =
        lookup_cached_facets(manager, tenant_id, resolved, prepared, opts);
    let had_cached_facets = facet_result.is_some();
    // A scoped request-cache hit and a current table both give whole-index
    // counts for this eligibility class; the page needs no facet collector.
    let whole_index_facets = facet_table::eligible(resolved, prepared, opts).and_then(|_| {
        facet_result
            .take()
            .or_else(|| facet_table::answer(resolved, prepared, opts))
    });
    let facets = if whole_index_facets.is_some() {
        None
    } else {
        facets
    };
    if !had_cached_facets {
        if let Some((total, values, stats, exhaustive, exhaustive_counts)) = &whole_index_facets {
            query_execution::maybe_cache_facets(
                manager,
                facet_cache_key.as_ref(),
                *total,
                values,
                stats,
                *exhaustive,
                *exhaustive_counts,
            );
        }
    }
    let tagged_facet_result =
        lookup_tagged_facets(manager, facet_cache_key.as_ref(), resolved, prepared, opts);

    let effective_around_lat_lng = effective_params.around_lat_lng.clone();
    let effective_around_radius = effective_params.around_radius.clone();
    if effective_params.limit == 0
        && geo.is_none()
        && !count_ordinary_rule_effects(resolved, prepared, distinct)
    {
        return execute_zero_limit_search(
            manager,
            resolved,
            prepared,
            preprocessed,
            opts,
            &parser,
            ZeroLimitSearchContext {
                effective_sort,
                facets,
                max_values_per_facet,
                facet_cache_key: facet_cache_key.as_ref(),
                facet_result: whole_index_facets.or(facet_result),
                effective_around_lat_lng,
                effective_around_radius,
                distinct,
            },
        );
    }

    let (effective_limit, allow_split_alternatives) =
        build_execution_limits(prepared, preprocessed);

    let ranked_search = execute_ranked_search(
        manager,
        resolved,
        preprocessed,
        prepared,
        &parser,
        RankedSearchContext {
            opts,
            geo: geo.as_ref(),
            effective_sort,
            facets,
            distinct,
            max_values_per_facet,
            query_text,
            facet_cache_key: facet_cache_key.as_ref(),
            // Whole-index counts are set below, after the page.
            facet_result,
            tagged_facet_result,
            effective_limit,
            allow_split_alternatives,
        },
    )?;

    let mut result = finalize_search_result(
        prepared,
        (ranked_search.ruled_result, ranked_search.exhaustive_nb_hits),
        whole_index_facets.or(ranked_search.facet_result),
        ranked_search.geo,
        effective_around_lat_lng,
        effective_around_radius,
    );
    result.tag_report = ranked_search.tag_report;
    Ok(result)
}

struct RuleEffectsResult {
    documents: Vec<crate::types::ScoredDocument>,
    total: usize,
    user_data: Vec<serde_json::Value>,
    applied_rules: Vec<String>,
    rendering_content: Option<serde_json::Value>,
}

struct RuleEffectsContext<'a> {
    forced_filter: Option<&'a crate::types::Filter>,
    counts: Option<RuleCountContext<'a>>,
    geo: Option<&'a crate::query::geo::GeoSearchInfo>,
}

/// TODO: Document lookup_cached_facets.
fn lookup_cached_facets(
    manager: &super::IndexManager,
    tenant_id: &str,
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) -> (Option<FacetCacheKey>, Option<FacetResultCache>) {
    let Some(facet_reqs) = opts.facets else {
        return (None, None);
    };

    if prepared
        .rule_effects
        .as_ref()
        .is_some_and(|effects| !effects.applied_rules.is_empty())
        || opts.geo.is_some_and(|geo| geo.has_geo_filter())
        || !facet_cache_supports_options(opts)
    {
        return (None, None);
    };

    // Cached entries are trimmed to maxValuesPerFacet. A facet-value search
    // must always scan the full value set instead of using a trimmed entry.
    if facet_reqs
        .iter()
        .any(|req| req.value_query.as_deref().is_some_and(|q| !q.is_empty()))
    {
        return (None, None);
    }

    let facet_fields = facet_reqs.iter().map(|req| req.field.clone()).collect();
    let filter_identity = serde_json::json!({
        "request": facet_cache_filter_identity(&prepared.effective_params),
        "dictionaryApplication": opts.dictionary_application_id
            .unwrap_or(crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID),
        "dictionaryContentSha256": opts.dictionary_snapshot
            .map(|snapshot| snapshot.content_sha256.as_str()),
    })
    .to_string();
    let cache_key = FacetCacheKey::new(
        tenant_id,
        filter_identity,
        prepared.query_text_rewritten.clone(),
        facet_fields,
    )
    .with_max_values_per_facet(opts.max_values_per_facet)
    .with_zero_limit(prepared.effective_params.limit == 0)
    .with_reader_generation(resolved.searcher.generation().clone());
    let cached_result = cached_facet_entry(manager, &cache_key, resolved, prepared, opts);
    (Some(cache_key), cached_result)
}

/// The routed search's own cached counts: the entry `execute_global_queries`
/// stores for a routed search, under `key.clone().tagged()`.
fn lookup_tagged_facets(
    manager: &super::IndexManager,
    key: Option<&FacetCacheKey>,
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) -> Option<FacetResultCache> {
    cached_facet_entry(manager, &key?.clone().tagged(), resolved, prepared, opts)
}

/// A fresh entry under `cache_key`, trimmed to this request.
fn cached_facet_entry(
    manager: &super::IndexManager,
    cache_key: &FacetCacheKey,
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) -> Option<FacetResultCache> {
    let facet_reqs = opts.facets?;
    // Keep a payload copy from blocking admission on this map shard.
    let cached = manager
        .facet_cache
        .get(cache_key)
        .map(|entry| Arc::clone(entry.value()));
    cached.and_then(|cached| {
        let (
            timestamp,
            count,
            facets_map,
            facets_stats,
            cached_exhaustive_facets,
            _,
            exhaustive_counts,
        ) = cached.as_ref();
        if timestamp.elapsed() >= std::time::Duration::from_secs(5) {
            tracing::debug!(
                "[FACET_CACHE] STALE ({}ms old)",
                timestamp.elapsed().as_millis()
            );
            return None;
        }

        tracing::debug!(
            "[FACET_CACHE] HIT ({}ms old)",
            timestamp.elapsed().as_millis()
        );
        let executor = QueryExecutor::new(resolved.index.converter(), prepared.schema.clone())
            .with_settings(resolved.settings.clone())
            .with_query(prepared.query_text_rewritten.clone())
            .with_max_values_per_facet(opts.max_values_per_facet);
        let trimmed = executor.trim_facet_counts(facets_map.clone(), facet_reqs);
        let trimmed_further = facets_map.iter().any(|(field, original_counts)| {
            let trimmed_len = trimmed.get(field).map(|values| values.len()).unwrap_or(0);
            trimmed_len < original_counts.len()
        });
        Some((
            *count,
            trimmed,
            facets_stats.clone(),
            *cached_exhaustive_facets && !trimmed_further,
            *exhaustive_counts,
        ))
    })
}

fn facet_cache_filter_identity(
    effective_params: &crate::index::manager::query::EffectiveSearchParams,
) -> String {
    let filter = effective_params
        .filter
        .as_ref()
        .map(|filter| format!("{filter:?}"));
    if filter.is_none()
        && effective_params.around_lat_lng.is_none()
        && effective_params.around_radius.is_none()
    {
        return String::new();
    }

    serde_json::json!({
        "filter": filter,
        "aroundLatLng": effective_params.around_lat_lng,
        "aroundRadius": effective_params.around_radius,
    })
    .to_string()
}

fn facet_cache_supports_options(opts: &SearchOptions<'_>) -> bool {
    let SearchOptions {
        geo: _,
        filter: _,
        forced_filter: _,
        sort: _,
        limit: _,
        offset: _,
        facets: _,
        distinct,
        max_values_per_facet: _,
        remove_stop_words,
        ignore_plurals,
        query_languages,
        query_type,
        typo_tolerance,
        advanced_syntax,
        remove_words_if_no_results,
        advanced_syntax_features,
        exact_on_single_word_query,
        disable_exact_on_attributes,
        enable_synonyms,
        key_enable_synonyms,
        enable_rules,
        rule_contexts,
        restrict_searchable_attrs,
        optional_filter_specs: _,
        sum_or_filters_scores: _,
        secured_hits_per_page_cap: _,
        decompound_query,
        settings_override,
        dictionary_application_id: _,
        dictionary_snapshot: _,
        all_query_words_optional,
        relevancy_strictness: _,
        min_proximity: _,
        ranking_synonym_store: _,
        ranking_plural_map: _,
        // The route is part of the cache key (`FacetCacheKey::tagged`).
        requires_todays_ranking: _,
        tag_fan_out: _,
        arrived: _,
        variant_optional_words: _,
        disable_variant_early_stop: _,
    } = opts;

    distinct.is_none()
        && remove_stop_words.is_none()
        && ignore_plurals.is_none()
        && query_languages.is_none()
        && query_type.is_none()
        && typo_tolerance.is_none()
        && advanced_syntax.is_none()
        && remove_words_if_no_results.is_none()
        && advanced_syntax_features.is_none()
        && exact_on_single_word_query.is_none()
        && disable_exact_on_attributes.is_none()
        && enable_synonyms.is_none()
        && key_enable_synonyms.is_none()
        && enable_rules.is_none()
        && rule_contexts.is_none()
        && restrict_searchable_attrs.is_none()
        && decompound_query.is_none()
        && settings_override.is_none()
        && !all_query_words_optional
}

/// TODO: Document sort_with_stage2_ranking.
fn sort_with_stage2_ranking(
    all_results: &mut Vec<crate::types::ScoredDocument>,
    effective_sort: Option<&Sort>,
    resolved: &ResolvedSearch,
    preprocessed: &PreprocessedQuery,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) {
    if !matches!(effective_sort, None | Some(Sort::ByRelevance)) {
        return;
    }

    sort_results_with_stage2_ranking(
        all_results,
        ranking_context(resolved, preprocessed, prepared, opts),
    );
}

fn ranking_context<'a>(
    resolved: &'a ResolvedSearch,
    preprocessed: &'a PreprocessedQuery,
    prepared: &'a PreparedSearchFilters,
    opts: &'a SearchOptions<'_>,
) -> Stage2RankingContext<'a> {
    let SearchOptions {
        all_query_words_optional,
        relevancy_strictness,
        min_proximity,
        ranking_synonym_store,
        ranking_plural_map,
        ..
    } = *opts;
    Stage2RankingContext {
        query_text: &prepared.parsed_query,
        searchable_paths: &prepared.searchable_paths,
        settings: resolved.settings.as_deref(),
        synonym_store: ranking_synonym_store.or(prepared.synonym_store.as_deref()),
        plural_map: ranking_plural_map.or(preprocessed.plural_map.as_ref()),
        query_type: preprocessed.query_type.as_str(),
        optional_filter_groups: prepared.effective_params.optional_filter_specs.as_deref(),
        sum_or_filters_scores: prepared.effective_params.sum_or_filters_scores,
        exact_on_single_word_query: &prepared.effective_params.exact_on_single_word_query,
        disable_exact_on_attributes: &prepared.effective_params.disable_exact_on_attributes,
        custom_normalization: &preprocessed.custom_normalization,
        keep_diacritics_on_characters: resolved
            .settings
            .as_ref()
            .map(|settings| settings.keep_diacritics_on_characters.as_str())
            .unwrap_or(""),
        camel_case_attributes: resolved
            .settings
            .as_ref()
            .map(|settings| settings.camel_case_attributes.as_slice())
            .unwrap_or(&[]),
        all_query_words_optional,
        relevancy_strictness,
        min_proximity,
    }
}

/// TODO: Document apply_rule_effects.
fn apply_rule_effects(
    all_results: Vec<crate::types::ScoredDocument>,
    total: usize,
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    query_text: &str,
    max_values_per_facet: Option<usize>,
    context: RuleEffectsContext<'_>,
) -> Result<RuleEffectsResult> {
    let RuleEffectsContext {
        counts: count_context,
        forced_filter,
        geo,
    } = context;
    let Some(effects) = prepared.rule_effects.as_ref() else {
        return Ok(RuleEffectsResult {
            documents: all_results,
            total,
            user_data: Vec::new(),
            applied_rules: Vec::new(),
            rendering_content: None,
        });
    };

    let hidden_count = if effects.hidden.is_empty() {
        0
    } else {
        let hidden_ids: HashSet<&str> = effects.hidden.iter().map(|id| id.as_str()).collect();
        all_results
            .iter()
            .filter(|doc| hidden_ids.contains(doc.document.id.as_str()))
            .count()
    };
    let original_ids = count_context.as_ref().map(|_| {
        all_results
            .iter()
            .map(|doc| doc.document.id.clone())
            .collect::<HashSet<_>>()
    });
    let executor = QueryExecutor::new(resolved.index.converter(), prepared.schema.clone())
        .with_settings(resolved.settings.clone())
        .with_query(query_text.to_string())
        .with_max_values_per_facet(max_values_per_facet);
    let mut documents = executor.apply_rules_to_results(
        &resolved.searcher,
        all_results,
        effects,
        prepared.effective_params.filter.as_ref(),
        forced_filter,
    )?;

    if let Some(geo) = geo {
        documents.retain(|doc| {
            let points = crate::query::geo::extract_all_geolocs(doc.document.fields.get("_geoloc"));
            crate::query::geo::best_geoloc_for_filter(&points, &geo.params).is_some()
        });
    }
    let total = match (count_context, original_ids) {
        (Some(context), Some(original_ids)) => {
            context.adjusted_total(&original_ids, &documents, effects)
        }
        _ => total.saturating_sub(hidden_count),
    };

    Ok(RuleEffectsResult {
        documents,
        total,
        user_data: effects.user_data.clone(),
        applied_rules: effects.applied_rules.clone(),
        rendering_content: effects.rendering_content.clone(),
    })
}

fn count_ordinary_rule_effects(
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    distinct: Option<u32>,
) -> bool {
    let counts_groups = distinct.is_some_and(|count| count > 0)
        && resolved
            .settings
            .as_ref()
            .is_some_and(|s| s.attribute_for_distinct.is_some());
    !counts_groups
        && prepared
            .rule_effects
            .as_ref()
            .is_some_and(|effects| !effects.pins.is_empty() || !effects.hidden.is_empty())
}

/// TODO: Document finalize_search_result.
fn finalize_search_result(
    prepared: &PreparedSearchFilters,
    (ruled_result, exhaustive_nb_hits): (RuleEffectsResult, bool),
    facet_result: Option<FacetResultCache>,
    geo: Option<crate::query::geo::GeoSearchInfo>,
    effective_around_lat_lng: Option<String>,
    effective_around_radius: Option<serde_json::Value>,
) -> SearchResult {
    let ruled_count = ruled_result.documents.len();
    let start = prepared.effective_params.offset.min(ruled_count);
    let end = (start + prepared.effective_params.limit).min(ruled_count);
    let final_docs = ruled_result.documents[start..end].to_vec();
    let (facets_map, facets_stats, exhaustive_facet_values, exhaustive_facets_count) =
        match facet_result {
            Some((_, facets, stats, exhaustive_facets, exhaustive_counts)) => {
                (facets, stats, exhaustive_facets, exhaustive_counts)
            }
            None => (HashMap::new(), HashMap::new(), true, true),
        };

    SearchResult {
        effective_enable_synonyms: prepared.effective_enable_synonyms,
        tag_report: None,
        documents: final_docs,
        total: ruled_result.total,
        facets: facets_map,
        facets_stats,
        user_data: ruled_result.user_data,
        applied_rules: ruled_result.applied_rules,
        parsed_query: prepared.parsed_query.clone(),
        exhaustive_facet_values,
        exhaustive_facets_count,
        exhaustive_rules_match: true,
        query_after_removal: None,
        rendering_content: ruled_result.rendering_content,
        geo,
        effective_around_lat_lng,
        effective_around_radius,
        exhaustive_nb_hits,
    }
}

/// Filter the searchable paths and weights to only include attributes listed in
/// `restrictSearchableAttributes`. Unavailable names cannot widen a text query.
fn apply_restrict_searchable_attrs(
    searchable_paths: Vec<String>,
    field_weights: Vec<f32>,
    restrict_searchable_attrs: Option<&[String]>,
) -> (Vec<String>, Vec<f32>) {
    if let Some(restrict) = restrict_searchable_attrs.filter(|attrs| !attrs.is_empty()) {
        let configured: Vec<_> = restrict
            .iter()
            .enumerate()
            .map(|(rank, name)| (name.as_str(), rank, false))
            .collect();
        let mut filtered_paths = Vec::new();
        let mut filtered_weights = Vec::new();
        for (index, path) in searchable_paths.iter().enumerate() {
            if resolve_searchable_attribute(path, &configured).is_some() {
                filtered_paths.push(path.clone());
                filtered_weights.push(field_weights[index]);
            }
        }
        (filtered_paths, filtered_weights)
    } else {
        (searchable_paths, field_weights)
    }
}

/// Assign exponentially decaying weights (100^-rank) to searchable paths based on
/// their position in `searchableAttributes`. An explicit list excludes unlisted paths.
pub(super) fn build_searchable_paths_with_weights(
    all_searchable_paths: &[String],
    searchable_attributes: Option<&[String]>,
) -> (Vec<String>, Vec<f32>) {
    match searchable_attributes {
        Some(attrs) if !attrs.is_empty() => {
            let mut weighted: Vec<(String, f32)> = Vec::new();
            let configured = configured_searchable_attributes(attrs);
            for path in all_searchable_paths {
                if let Some((rank, _)) = resolve_searchable_attribute(path, &configured) {
                    weighted.push((path.clone(), 100_f32.powi(-(rank as i32))));
                }
            }

            weighted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            let paths: Vec<String> = weighted.iter().map(|(p, _)| p.clone()).collect();
            let weights: Vec<f32> = weighted.iter().map(|(_, w)| *w).collect();
            (paths, weights)
        }
        _ => {
            let weights = vec![1.0; all_searchable_paths.len()];
            (all_searchable_paths.to_vec(), weights)
        }
    }
}

/// Build the query after removal markup for removeWordsIfNoResults retry.
/// Kept words are plain, removed words are wrapped in `<em>` tags.
pub(super) fn apply_remove_words_fallback(
    manager: &super::IndexManager,
    tenant_id: &str,
    query_text: &str,
    remove_strategy: &str,
    opts: &SearchOptions<'_>,
) -> Option<SearchResult> {
    let words: Vec<&str> = query_text.split_whitespace().collect();
    if words.len() <= 1 {
        return None;
    }
    let fallback_queries: Vec<(String, usize)> = match remove_strategy {
        "lastWords" => (1..words.len())
            .map(|drop| (words[..words.len() - drop].join(" "), drop))
            .collect(),
        "firstWords" => (1..words.len())
            .map(|drop| (words[drop..].join(" "), drop))
            .collect(),
        _ => return None,
    };
    for (fallback_q, drop_count) in &fallback_queries {
        let retry_opts = SearchOptions {
            remove_words_if_no_results: Some("none"),
            ..*opts
        };
        if let Ok(mut retry) = manager.search_full_with_stop_words_with_hits_per_page_cap(
            tenant_id,
            fallback_q,
            &retry_opts,
        ) {
            if retry.total > 0 {
                retry.query_after_removal = Some(build_query_after_removal_markup(
                    &words,
                    remove_strategy,
                    *drop_count,
                ));
                return Some(retry);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// TODO: Document lookup_cached_facets_returns_cached_hit_with_computed_key.
    #[tokio::test]
    async fn lookup_cached_facets_returns_cached_hit_with_computed_key() {
        let temp_dir = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp_dir.path());
        let tenant_id = "tenant_lookup_cached_facets";
        manager.create_tenant(tenant_id).unwrap();

        let facet_requests = vec![crate::types::FacetRequest {
            field: "brand".to_string(),
            path: "/brand".to_string(),
            value_query: None,
        }];
        let opts = SearchOptions {
            facets: Some(&facet_requests),
            ..SearchOptions::default()
        };
        let query_text = "shoe";

        let resolved = manager.resolve_search_settings(tenant_id, None).unwrap();
        let preprocessed = preprocess_query(
            tenant_id,
            &resolved.settings,
            query_text,
            &opts,
            manager
                .dictionary_manager()
                .map(|m| m.snapshot(tenant_id).unwrap())
                .as_ref(),
        );
        let prepared = prepare_search_filters(
            &manager,
            tenant_id,
            query_text,
            &resolved,
            &preprocessed,
            &opts,
        )
        .unwrap();

        let identity = serde_json::json!({"request":"", "dictionaryApplication":"_default", "dictionaryContentSha256":null}).to_string();
        let expected_cache_key =
            FacetCacheKey::new(tenant_id, identity, query_text, vec!["brand".to_string()])
                .with_reader_generation(resolved.searcher.generation().clone());
        let cached_facets = HashMap::from([(
            "brand".to_string(),
            vec![crate::types::FacetCount {
                path: "Nike".to_string(),
                count: 1,
            }],
        )]);
        let cached_stats = HashMap::new();
        manager.facet_cache.insert(
            expected_cache_key.clone(),
            Arc::new((
                std::time::Instant::now(),
                1,
                cached_facets.clone(),
                cached_stats.clone(),
                true,
                1024, // Conservative weight for this small synthetic entry.
                true, // Exact cached counts.
            )),
        );

        let (cache_key, cache_result) =
            lookup_cached_facets(&manager, tenant_id, &resolved, &prepared, &opts);

        assert_eq!(cache_key, Some(expected_cache_key));
        let (count, facets, stats, exhaustive, counts_exhaustive) =
            cache_result.expect("expected cached facets");
        assert!(counts_exhaustive);
        assert_eq!(count, 1);
        assert_eq!(facets["brand"][0].path, "Nike");
        assert_eq!(stats, cached_stats);
        assert!(exhaustive);
    }

    /// TODO: Document lookup_cached_facets_separates_geo_rule_constraints.
    #[tokio::test]
    async fn lookup_cached_facets_separates_geo_rule_constraints() {
        let temp_dir = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp_dir.path());
        let tenant_id = "tenant_lookup_cached_facets_geo";
        manager.create_tenant(tenant_id).unwrap();

        let facet_requests = vec![crate::types::FacetRequest {
            field: "brand".to_string(),
            path: "/brand".to_string(),
            value_query: None,
        }];
        let opts = SearchOptions {
            facets: Some(&facet_requests),
            ..SearchOptions::default()
        };
        let query_text = "shoe";

        let resolved = manager.resolve_search_settings(tenant_id, None).unwrap();
        let preprocessed = preprocess_query(
            tenant_id,
            &resolved.settings,
            query_text,
            &opts,
            manager
                .dictionary_manager()
                .map(|m| m.snapshot(tenant_id).unwrap())
                .as_ref(),
        );
        let mut cached_prepared = prepare_search_filters(
            &manager,
            tenant_id,
            query_text,
            &resolved,
            &preprocessed,
            &opts,
        )
        .unwrap();
        cached_prepared.effective_params.around_lat_lng = Some("40.7128,-74.0060".to_string());
        cached_prepared.effective_params.around_radius = Some(serde_json::json!(1000));

        let cached_key = FacetCacheKey::new(
            tenant_id,
            serde_json::json!({"request":facet_cache_filter_identity(&cached_prepared.effective_params), "dictionaryApplication":"_default", "dictionaryContentSha256":null}).to_string(),
            query_text,
            vec!["brand".to_string()],
        )
        .with_reader_generation(resolved.searcher.generation().clone());
        manager.facet_cache.insert(
            cached_key.clone(),
            Arc::new((
                std::time::Instant::now(),
                1,
                HashMap::from([(
                    "brand".to_string(),
                    vec![crate::types::FacetCount {
                        path: "Near".to_string(),
                        count: 1,
                    }],
                )]),
                HashMap::new(),
                true,
                1024, // Conservative weight for this small synthetic entry.
                true, // Exact cached counts.
            )),
        );

        let mut different_geo_prepared = prepare_search_filters(
            &manager,
            tenant_id,
            query_text,
            &resolved,
            &preprocessed,
            &opts,
        )
        .unwrap();
        different_geo_prepared.effective_params.around_lat_lng =
            Some("34.0522,-118.2437".to_string());
        different_geo_prepared.effective_params.around_radius = Some(serde_json::json!(5000));

        let (hit_key, hit_result) =
            lookup_cached_facets(&manager, tenant_id, &resolved, &cached_prepared, &opts);
        assert_eq!(hit_key, Some(cached_key.clone()));
        assert!(
            hit_result.is_some(),
            "matching geo constraints must reuse the warm entry"
        );

        let (miss_key, miss_result) = lookup_cached_facets(
            &manager,
            tenant_id,
            &resolved,
            &different_geo_prepared,
            &opts,
        );
        assert_ne!(
            miss_key,
            Some(cached_key),
            "geo-constrained searches must not share a facet cache key"
        );
        assert!(
            miss_result.is_none(),
            "a warm cache entry from one geo scope must not satisfy a different geo scope"
        );
    }
}
