//! Whether the prepared facet table (`ranking/prepared/facet_table.rs`) may
//! answer a request's facets, and its answer.
//!
//! The table holds counts over every live record, so it may answer only a
//! request whose matches are every live record: one exact check, made after
//! `prepare_search_filters` has merged every filter a request can carry (a
//! secured key's forced filters, the forced-filters header, facetFilters,
//! numericFilters, tagFilters and every rule's filters all arrive in the
//! effective filter). A miss here would show a restricted key counts of
//! records it may not see, so every option is named and anything not proven
//! harmless sends the request down today's path.
use super::query_execution::{FacetResultCache, PreparedSearchFilters};
use super::ResolvedSearch;
use crate::index::rules::RuleEffects;
use crate::index::SearchOptions;
use crate::query::executor::{facet_value_limit, MAX_FACET_VALUES};
use crate::types::FacetRequest;
use std::collections::{HashMap, HashSet};

/// The table's facets for this request, its nbHits (every live record),
/// and whether every value fitted; `None` sends the request down today's
/// path. Reads the table only if it was built on exactly the segments and
/// deletes of the searcher this request holds.
pub(super) fn answer(
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'_>,
) -> Option<FacetResultCache> {
    let requests = eligible(resolved, prepared, opts)?;
    let table = resolved
        .index
        .ranking_columns
        .facet_table(resolved.searcher.generation().segments())?;
    let limit = facet_value_limit(opts.max_values_per_facet, resolved.settings.as_deref());
    let mut facets = HashMap::with_capacity(requests.len());
    let mut stats = HashMap::new();
    let mut every_value = true;
    for request in requests {
        let counts = table.attribute(&request.field)?;
        facets.insert(
            request.field.clone(),
            counts.top.iter().take(limit).cloned().collect(),
        );
        if let Some(attribute_stats) = &counts.stats {
            stats.insert(request.field.clone(), attribute_stats.clone());
        }
        every_value &= counts.distinct <= limit;
    }
    #[cfg(any(test, feature = "test-support"))]
    resolved.index.ranking_columns.note_facet_table_read();
    Some((table.records(), facets, stats, every_value, true))
}

/// The requests the table may answer, or `None` when anything in the
/// request or its rules could make its matches other than every live record
/// or its facet values other than the plain top values.
pub(super) fn eligible<'a>(
    resolved: &ResolvedSearch,
    prepared: &PreparedSearchFilters,
    opts: &SearchOptions<'a>,
) -> Option<&'a [FacetRequest]> {
    // Every option is named so a new one cannot be missed: each either
    // fails the check below or is stated here not to change what the empty
    // query matches or which facet values it returns.
    let SearchOptions {
        geo,
        filter,
        forced_filter,
        facets,
        distinct,
        max_values_per_facet,
        optional_filter_specs,
        // The page's order and size; counts and nbHits are over every match.
        sort: _,
        limit: _,
        offset: _,
        secured_hits_per_page_cap: _,
        // Shape how query words match; the effective query is checked empty
        // below, and an empty query matches every record.
        remove_stop_words: _,
        ignore_plurals: _,
        query_languages: _,
        query_type: _,
        typo_tolerance: _,
        advanced_syntax: _,
        remove_words_if_no_results: _,
        advanced_syntax_features: _,
        exact_on_single_word_query: _,
        disable_exact_on_attributes: _,
        enable_synonyms: _,
        key_enable_synonyms: _,
        restrict_searchable_attrs: _,
        decompound_query: _,
        dictionary_application_id: _,
        dictionary_snapshot: _,
        all_query_words_optional: _,
        // Rules are judged by their effects, after they were applied.
        enable_rules: _,
        rule_contexts: _,
        // Boosts only order the page; their filters are checked below.
        sum_or_filters_scores: _,
        // Order only; the facet attributes come from the physical index
        // (`resolve_search_settings`) and are checked against the table.
        settings_override: _,
        relevancy_strictness: _,
        min_proximity: _,
        ranking_synonym_store: _,
        ranking_plural_map: _,
        requires_todays_ranking: _,
        tag_fan_out: _,
        arrived: _,
        variant_optional_words: _,
        disable_variant_early_stop: _,
    } = *opts;
    let settings = resolved.settings.as_deref();
    let requests = facets.filter(|requests| !requests.is_empty())?;
    let mut fields = HashSet::with_capacity(requests.len());
    let plain_requests = requests.iter().all(|request| {
        request.value_query.as_deref().is_none_or(str::is_empty)
            && request.path == format!("/{}", request.field)
            && fields.insert(request.field.as_str())
    });
    let empty_query = prepared.query_text_rewritten.trim().is_empty()
        && prepared.parsed_query.trim().is_empty()
        && prepared
            .expanded_queries
            .iter()
            .all(|query| query.trim().is_empty());
    let effective = &prepared.effective_params;
    let unfiltered = filter.is_none() && forced_filter.is_none() && effective.filter.is_none();
    let no_geo = geo.is_none_or(|geo| !geo.has_geo_filter())
        && effective.around_lat_lng.is_none()
        && effective.around_radius.is_none();
    let no_optional_filters = optional_filter_specs.is_none_or(<[_]>::is_empty)
        && effective
            .optional_filter_specs
            .as_ref()
            .is_none_or(Vec::is_empty);
    // Without a request's distinct the index default applies (HTTP resolves
    // it before the engine; other callers are judged the same way).
    let index_distinct = settings
        .and_then(|settings| settings.distinct.as_ref())
        .map_or(0, |distinct| distinct.as_count());
    let no_distinct = distinct.unwrap_or(index_distinct) == 0;
    let values_fit = max_values_per_facet
        .or(settings.map(|settings| settings.max_values_per_facet as usize))
        .is_none_or(|values| values <= MAX_FACET_VALUES);
    let rules_keep_matches = prepared
        .rule_effects
        .as_ref()
        .is_none_or(rules_keep_every_match);
    (plain_requests
        && empty_query
        && unfiltered
        && no_geo
        && no_optional_filters
        && no_distinct
        && values_fit
        && rules_keep_matches)
        .then_some(requests)
}

/// No applied rule hides, pins, filters, boosts, places, restricts or
/// rewrites. User data, rendering content and hitsPerPage leave the matches
/// and their counts alone. Every field is named so a new effect is judged.
fn rules_keep_every_match(effects: &RuleEffects) -> bool {
    let RuleEffects {
        enable_synonyms: _,
        pins,
        hidden,
        filters,
        facet_filters,
        numeric_filters,
        optional_filters,
        tag_filters,
        automatic_facet_filters,
        automatic_optional_facet_filters,
        generated_facet_filters,
        generated_optional_facet_filters,
        around_lat_lng,
        around_radius,
        restrict_searchable_attributes,
        query_edits,
        rewritten_query,
        // Feed the generated filters above, or only shape the response.
        facet_captures: _,
        filter_promotes: _,
        user_data: _,
        applied_rules: _,
        hits_per_page: _,
        rendering_content: _,
    } = effects;
    pins.is_empty()
        && hidden.is_empty()
        && filters.is_none()
        && facet_filters.is_empty()
        && numeric_filters.is_empty()
        && optional_filters.is_empty()
        && tag_filters.is_empty()
        && automatic_facet_filters.is_empty()
        && automatic_optional_facet_filters.is_empty()
        && generated_facet_filters.is_empty()
        && generated_optional_facet_filters.is_empty()
        && around_lat_lng.is_none()
        && around_radius.is_none()
        && restrict_searchable_attributes.is_none()
        && query_edits.is_none()
        && rewritten_query.is_none()
}
