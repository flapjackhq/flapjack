//! Stub summary for single_interleaving.rs.
use std::collections::HashMap;
use std::sync::Arc;

use flapjack::dictionaries::manager::DictionarySnapshot;
use flapjack::error::FlapjackError;
use flapjack::experiments::interleaving::{team_draft_interleave, Team};
use flapjack::index::settings::IndexSettings;
use flapjack::query::executor::MAX_FACET_VALUES;
use flapjack::types::{FacetRequest, SearchResult};

use crate::dto::SearchRequest;
use crate::handlers::replicas::resolve_search_target;
use crate::handlers::AppState;

use super::experiments::ExperimentContext;
use super::hybrid::HybridSearchInputs;
use super::pipeline::{hybrid_fetch_window, PreparedSearchParams};
use super::single_execution::prepare_search_params;
use super::single_support::resolve_effective_relevancy_strictness;

pub(super) struct CoreSearchContext<'a> {
    pub(super) state: &'a Arc<AppState>,
    pub(super) effective_index: &'a str,
    pub(super) dictionary_application_id: &'a str,
    pub(super) req: &'a SearchRequest,
    pub(super) params: &'a mut PreparedSearchParams,
    pub(super) experiment_ctx: Option<ExperimentContext>,
    pub(super) assignment_query_id: &'a str,
    pub(super) hybrid_inputs: HybridSearchInputs<'a>,
    pub(super) secured_hits_per_page_cap: Option<usize>,
}

#[derive(Clone, Copy)]
struct SearchInvocation<'a> {
    state: &'a Arc<AppState>,
    req: &'a SearchRequest,
    params: &'a PreparedSearchParams,
    secured_hits_per_page_cap: Option<usize>,
    dictionary_application_id: &'a str,
    dictionary_snapshot: Option<&'a flapjack::dictionaries::manager::DictionarySnapshot>,
}

impl SearchInvocation<'_> {
    /// Executes a search against the given tenant index, resolving virtual replica
    /// settings and dictionary scope before delegating to the core search engine.
    fn run(
        self,
        tenant_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResult, FlapjackError> {
        let resolved_target = resolve_search_target(self.state, tenant_id);
        let dictionary_application_id = self.dictionary_application_id;
        // Promoted records must match every mandatory filter, the key's included.
        let mandatory_filter = crate::handlers::restrictions::and_forced(
            self.req.key_filter.clone(),
            self.req.forced_filter.as_ref(),
        );
        let effective_relevancy_strictness = resolve_effective_relevancy_strictness(
            self.req,
            resolved_target.settings_override.as_ref(),
        );

        self.state
            .manager
            .search_full_with_stop_words_with_hits_per_page_cap(
                &resolved_target.data_index,
                &self.req.query,
                &flapjack::index::SearchOptions {
                    geo: Some(&self.params.geo_params),
                    filter: self.params.filter.as_ref(),
                    forced_filter: mandatory_filter.as_ref(),
                    sort: self.params.sort.as_ref(),
                    limit,
                    offset,
                    facets: self.params.facet_requests.as_deref(),
                    distinct: self.params.distinct_count,
                    max_values_per_facet: self.req.max_values_per_facet,
                    remove_stop_words: self.req.remove_stop_words.as_ref(),
                    ignore_plurals: self.req.ignore_plurals.as_ref(),
                    query_languages: self.req.query_languages.as_ref(),
                    query_type: self.req.query_type_prefix.as_deref(),
                    typo_tolerance: self.params.typo_tolerance,
                    advanced_syntax: self.req.advanced_syntax,
                    remove_words_if_no_results: self.req.remove_words_if_no_results.as_deref(),
                    optional_filter_specs: self.params.optional_filter_groups.as_deref(),
                    sum_or_filters_scores: self.params.sum_or_filters_scores,
                    exact_on_single_word_query: self.req.exact_on_single_word_query.as_deref(),
                    disable_exact_on_attributes: self.req.disable_exact_on_attributes.as_deref(),
                    enable_synonyms: self.req.enable_synonyms,
                    key_enable_synonyms: self.req.key_enable_synonyms,
                    enable_rules: self.params.effective_enable_rules,
                    rule_contexts: self.req.rule_contexts.as_deref(),
                    restrict_searchable_attrs: self.req.restrict_searchable_attributes.as_deref(),
                    secured_hits_per_page_cap: self.secured_hits_per_page_cap,
                    // None is the core's enabled default; preserve only an override.
                    decompound_query: self.req.decompound_query.filter(|enabled| !enabled),
                    settings_override: resolved_target.settings_override.as_ref(),
                    dictionary_application_id: Some(dictionary_application_id),
                    dictionary_snapshot: self.dictionary_snapshot,
                    all_query_words_optional: self.params.all_query_words_optional,
                    variant_optional_words: self.req.variant_optional_words.is_some(),
                    disable_variant_early_stop: self.req.disable_variant_early_stop,
                    relevancy_strictness: Some(effective_relevancy_strictness),
                    min_proximity: self.req.min_proximity,
                    advanced_syntax_features: self.req.advanced_syntax_features.as_deref(),
                    ranking_synonym_store: None,
                    ranking_plural_map: None,
                    requires_todays_ranking: self.params.requires_todays_ranking,
                    tag_fan_out: self.req.tag_fan_out.as_ref(),
                    arrived: self.req.arrived,
                },
            )
    }
}

/// Facet values use the ordinary request preparation and core invocation;
/// only their requested facet, value cap and empty hit window differ.
pub(in crate::handlers) fn execute_facet_search(
    state: &Arc<AppState>,
    index: &str,
    request: &SearchRequest,
    facet: FacetRequest,
    settings: &IndexSettings,
    dictionary_application_id: Option<&str>,
) -> Result<SearchResult, FlapjackError> {
    let mut req = request.clone();
    req.validate()?;
    super::geo::resolve_around_lat_lng_via_ip(&mut req, &state.geoip_reader);
    req.max_values_per_facet = Some(MAX_FACET_VALUES);
    let settings = Some(Arc::new(settings.clone()));
    let mut params = prepare_search_params(state, index, &mut req, false, settings)?;
    params.facet_requests = Some(vec![facet]);
    let application = dictionary_application_id
        .unwrap_or(flapjack::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID);
    let snapshot = execution_dictionary_snapshot(state, &req, application)?;
    SearchInvocation {
        state,
        req: &req,
        params: &params,
        secured_hits_per_page_cap: None,
        dictionary_application_id: application,
        dictionary_snapshot: req.dictionary_snapshot.as_deref().or(snapshot.as_ref()),
    }
    .run(index, 0, 0)
}

/// Already admitted snapshots retain their view; otherwise capture the same
/// application snapshot ordinary search takes at execution.
fn execution_dictionary_snapshot(
    state: &AppState,
    req: &SearchRequest,
    application: &str,
) -> Result<Option<DictionarySnapshot>, FlapjackError> {
    if req.dictionary_snapshot.is_some() {
        return Ok(None);
    }
    state
        .manager
        .dictionary_manager()
        .map(|manager| manager.snapshot(application))
        .transpose()
        .map_err(|error| FlapjackError::ApplicationConfigurationUnavailable(error.to_string()))
}

struct CoreSearchOutcome {
    result: SearchResult,
    experiment_ctx: Option<ExperimentContext>,
    is_interleaving: bool,
}

struct InterleavingRequest<'a> {
    effective_index: &'a str,
    variant_index: String,
    assignment_query_id: &'a str,
}

struct InterleavingPage<'a> {
    interleave_k: usize,
    hits_per_page: usize,
    offset: usize,
    assignment_query_id: &'a str,
}

/// TODO: Document execute_core_search.
pub(super) fn execute_core_search(
    context: CoreSearchContext<'_>,
) -> Result<(SearchResult, Option<ExperimentContext>, bool), FlapjackError> {
    let CoreSearchContext {
        state,
        effective_index,
        dictionary_application_id,
        req,
        params,
        experiment_ctx,
        assignment_query_id,
        hybrid_inputs,
        secured_hits_per_page_cap,
    } = context;

    apply_hybrid_fetch_window(req, params, hybrid_inputs);
    params.effective_relevancy_strictness = resolve_effective_relevancy_strictness(
        req,
        resolve_search_target(state, effective_index)
            .settings_override
            .as_ref(),
    );

    let dictionary_snapshot = execution_dictionary_snapshot(state, req, dictionary_application_id)?;
    let invocation = SearchInvocation {
        state,
        req,
        params,
        secured_hits_per_page_cap,
        dictionary_application_id,
        dictionary_snapshot: req
            .dictionary_snapshot
            .as_deref()
            .or(dictionary_snapshot.as_ref()),
    };
    let CoreSearchOutcome {
        result,
        experiment_ctx,
        is_interleaving,
    } = run_initial_search(
        invocation,
        effective_index,
        experiment_ctx,
        assignment_query_id,
    )?;
    Ok((result, experiment_ctx, is_interleaving))
}

fn apply_hybrid_fetch_window(
    req: &SearchRequest,
    params: &mut PreparedSearchParams,
    hybrid_inputs: HybridSearchInputs<'_>,
) {
    params.is_hybrid_active = hybrid_inputs.is_hybrid_active();
    if params.is_hybrid_active {
        params.fetch_limit = hybrid_fetch_window(params.hits_per_page, req.pagination_offset());
        params.fetch_offset = 0;
    }
}

/// Merges control and variant search results using team-draft interleaving for
/// A/B test experiments, paginating the interleaved list and recording team assignments.
fn build_interleaved_result(
    control_result: SearchResult,
    variant_result: SearchResult,
    page: InterleavingPage<'_>,
    experiment_ctx: Option<&mut ExperimentContext>,
) -> SearchResult {
    let control_ids: Vec<&str> = control_result
        .documents
        .iter()
        .map(|doc| doc.document.id.as_str())
        .collect();
    let variant_ids: Vec<&str> = variant_result
        .documents
        .iter()
        .map(|doc| doc.document.id.as_str())
        .collect();
    let interleaved = team_draft_interleave(
        &control_ids,
        &variant_ids,
        page.interleave_k,
        experiment_ctx
            .as_ref()
            .map(|context| context.experiment_id.as_str())
            .unwrap_or(""),
        page.assignment_query_id,
    );

    let control_map: HashMap<String, flapjack::types::ScoredDocument> = control_result
        .documents
        .iter()
        .cloned()
        .map(|doc| (doc.document.id.clone(), doc))
        .collect();
    let variant_map: HashMap<String, flapjack::types::ScoredDocument> = variant_result
        .documents
        .iter()
        .cloned()
        .map(|doc| (doc.document.id.clone(), doc))
        .collect();

    let interleaved_docs_with_team: Vec<(flapjack::types::ScoredDocument, String)> = interleaved
        .into_iter()
        .filter_map(|item| {
            let team_label = match item.team {
                Team::A => "control",
                Team::B => "variant",
            };
            let doc = match item.team {
                Team::A => control_map
                    .get(&item.doc_id)
                    .cloned()
                    .or_else(|| variant_map.get(&item.doc_id).cloned()),
                Team::B => variant_map
                    .get(&item.doc_id)
                    .cloned()
                    .or_else(|| control_map.get(&item.doc_id).cloned()),
            };
            doc.map(|scored_doc| (scored_doc, team_label.to_string()))
        })
        .collect();

    let total_interleaved = interleaved_docs_with_team.len();
    let page_start = page.offset.min(total_interleaved);
    let page_end = (page_start + page.hits_per_page).min(total_interleaved);
    let page_slice = &interleaved_docs_with_team[page_start..page_end];

    if let Some(context) = experiment_ctx {
        context.variant_synonyms = variant_result.effective_enable_synonyms;
        context.interleaved_teams = Some(
            page_slice
                .iter()
                .map(|(doc, team)| (doc.document.id.clone(), team.clone()))
                .collect(),
        );
    }

    SearchResult {
        effective_enable_synonyms: control_result.effective_enable_synonyms,
        tag_report: None,
        documents: page_slice.iter().map(|(doc, _)| doc.clone()).collect(),
        total: total_interleaved,
        facets: control_result.facets,
        facets_stats: control_result.facets_stats,
        user_data: control_result.user_data,
        applied_rules: control_result.applied_rules,
        parsed_query: control_result.parsed_query,
        exhaustive_facet_values: control_result.exhaustive_facet_values,
        exhaustive_facets_count: control_result.exhaustive_facets_count,
        exhaustive_rules_match: control_result.exhaustive_rules_match,
        query_after_removal: control_result.query_after_removal,
        rendering_content: control_result.rendering_content,
        geo: control_result.geo,
        effective_around_lat_lng: control_result.effective_around_lat_lng,
        effective_around_radius: control_result.effective_around_radius,
        exhaustive_nb_hits: control_result.exhaustive_nb_hits,
    }
}

/// Runs both control and variant searches for an interleaving experiment, falling
/// back to control-only results if the variant index is not found.
fn run_interleaved_search(
    invocation: SearchInvocation<'_>,
    request: InterleavingRequest<'_>,
    mut experiment_ctx: Option<ExperimentContext>,
) -> Result<CoreSearchOutcome, FlapjackError> {
    let interleave_k = invocation
        .params
        .fetch_limit
        .saturating_add(invocation.params.fetch_offset)
        .max(invocation.params.hits_per_page);
    let control_result = invocation.run(request.effective_index, interleave_k, 0)?;

    match invocation.run(&request.variant_index, interleave_k, 0) {
        Ok(variant_result) => Ok(CoreSearchOutcome {
            result: build_interleaved_result(
                control_result,
                variant_result,
                InterleavingPage {
                    interleave_k,
                    hits_per_page: invocation.params.hits_per_page,
                    offset: invocation.req.pagination_offset(),
                    assignment_query_id: request.assignment_query_id,
                },
                experiment_ctx.as_mut(),
            ),
            experiment_ctx,
            is_interleaving: true,
        }),
        Err(FlapjackError::TenantNotFound(_)) => Ok(CoreSearchOutcome {
            result: invocation.run(
                request.effective_index,
                invocation.params.fetch_limit,
                invocation.params.fetch_offset,
            )?,
            experiment_ctx: None,
            is_interleaving: false,
        }),
        Err(error) => Err(error),
    }
}

/// Dispatches the initial search: returns empty results if pagination limit is exceeded,
/// runs interleaved search if an experiment is active, or performs a standard search.
fn run_initial_search(
    invocation: SearchInvocation<'_>,
    effective_index: &str,
    experiment_ctx: Option<ExperimentContext>,
    assignment_query_id: &str,
) -> Result<CoreSearchOutcome, FlapjackError> {
    if invocation.params.pagination_limited_exceeded {
        let mut limited = invocation.run(effective_index, 0, 0)?;
        limited.documents.clear();
        return Ok(CoreSearchOutcome {
            result: limited,
            experiment_ctx,
            is_interleaving: false,
        });
    }

    if let Some(variant_index) = experiment_ctx
        .as_ref()
        .and_then(|context| context.interleaving_variant_index.clone())
    {
        return run_interleaved_search(
            invocation,
            InterleavingRequest {
                effective_index,
                variant_index,
                assignment_query_id,
            },
            experiment_ctx,
        );
    }

    Ok(CoreSearchOutcome {
        result: invocation.run(
            effective_index,
            invocation.params.fetch_limit,
            invocation.params.fetch_offset,
        )?,
        experiment_ctx,
        is_interleaving: false,
    })
}
