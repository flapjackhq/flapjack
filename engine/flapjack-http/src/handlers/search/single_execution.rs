use axum::{extract::State, Json};
use std::sync::Arc;
use std::time::Instant;

use flapjack::error::FlapjackError;
use flapjack::index::DEFAULT_RELEVANCY_STRICTNESS;

use crate::dto::SearchRequest;
use crate::handlers::replicas::resolve_search_target;
use crate::handlers::AppState;

use super::experiments::{resolve_experiment_context, ExperimentContext};
use super::geo::resolve_around_lat_lng_via_ip;
use super::hybrid::{
    apply_hybrid_fusion, resolve_hybrid_search_inputs, HybridFusionContext, HybridSearchInputs,
};
use super::personalization::{resolve_personalization_context, PersonalizationContext};
use super::pipeline::{measure_search_phase, PreparedSearchParams};
use super::response::{format_search_response, ResponseAssemblyContext};
use super::single_interleaving::{execute_core_search, CoreSearchContext};
use super::single_support::{
    apply_similar_query_override, build_facet_requests, normalize_query_languages,
    resolve_distinct_count, resolve_optional_filter_groups, resolve_search_sort,
    resolve_search_window, resolve_typo_tolerance,
};
use super::transforms::{apply_reranking_and_transforms, TransformContext};

/// Top-level single-index search orchestrator: validates the request, resolves
/// experiment/personalization/hybrid context, executes search on a blocking thread,
/// applies post-search transforms, and assembles the Algolia-compatible JSON response.
pub(super) async fn search_single_with_secured_hits_per_page_cap(
    State(state): State<Arc<AppState>>,
    index_name: String,
    mut req: SearchRequest,
    secured_hits_per_page_cap: Option<usize>,
    can_see_unretrievable: bool,
    dictionary_application_id: Option<String>,
) -> Result<Json<serde_json::Value>, FlapjackError> {
    if let (Some(length), Some(cap)) = (req.length.as_mut(), secured_hits_per_page_cap) {
        *length = (*length).min(cap);
    }
    req.validate()?;
    resolve_around_lat_lng_via_ip(&mut req, &state.geoip_reader);

    let enqueue_time = Instant::now();
    req.arrived.get_or_insert(enqueue_time);

    let query_id = if req.click_analytics == Some(true) {
        Some(hex::encode(uuid::Uuid::new_v4().as_bytes()))
    } else {
        None
    };
    let assignment_query_id = query_id
        .clone()
        .unwrap_or_else(|| hex::encode(uuid::Uuid::new_v4().as_bytes()));
    let (effective_index, experiment_ctx) =
        resolve_experiment_context(&state, &index_name, &mut req, &assignment_query_id);

    if req.hide_unretrievable
        && experiment_ctx
            .as_ref()
            .is_some_and(|ctx| ctx.interleaving_variant_index.is_some())
    {
        return Err(FlapjackError::InvalidQuery(
            "Hidden attributes are unavailable with interleaving".into(),
        ));
    }
    let index_settings = if req.hide_unretrievable {
        crate::handlers::restrictions::settings_for_search_read_async(
            &state,
            &index_name,
            &effective_index,
        )
        .await?
    } else {
        state.manager.get_settings(&effective_index)
    };
    if req.forced_filter.is_some() {
        reject_forced_non_keyword(&state, &effective_index, &req)?;
        if let Some(variant) = experiment_ctx
            .as_ref()
            .and_then(|ctx| ctx.interleaving_variant_index.as_deref())
        {
            reject_forced_non_keyword(&state, variant, &req)?;
        }
    }
    let (query_vector, hybrid_params) =
        resolve_hybrid_search_inputs(&state, &effective_index, &req).await;
    let dictionary_application_id = dictionary_application_id
        .unwrap_or_else(|| flapjack::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID.to_string());

    let personalization_ctx =
        resolve_personalization_context(&state, &req, index_settings.as_deref()).await;

    tokio::task::spawn_blocking(move || {
        search_single_sync(SearchSyncContext {
            state,
            index_name,
            effective_index,
            dictionary_application_id,
            req,
            index_settings,
            secured_hits_per_page_cap,
            can_see_unretrievable_attributes: can_see_unretrievable,
            enqueue_time,
            query_id,
            assignment_query_id,
            experiment_ctx,
            personalization_ctx,
            query_vector,
            hybrid_params,
        })
    })
    .await
    .map_err(|error| FlapjackError::InvalidQuery(format!("spawn_blocking join error: {}", error)))?
}

/// Resolves all search parameters from the request and index settings into a
/// `PreparedSearchParams` struct: filters, sort, facets, pagination, typo tolerance, and rules.
pub(super) fn prepare_search_params(
    state: &AppState,
    effective_index: &str,
    req: &mut SearchRequest,
    has_personalization: bool,
    admitted_settings: Option<Arc<flapjack::index::settings::IndexSettings>>,
) -> Result<PreparedSearchParams, FlapjackError> {
    let filter = crate::handlers::restrictions::and_forced(
        req.build_combined_filter()?,
        req.forced_filter.as_ref(),
    );
    let sort = resolve_search_sort(req)?;
    let loaded_settings = if req.hide_unretrievable {
        admitted_settings
    } else {
        state.manager.get_settings(effective_index)
    };
    if req.hits_per_page.is_none() {
        req.hits_per_page = loaded_settings
            .as_ref()
            .map(|settings| settings.hits_per_page as usize);
        req.validate()?;
    }
    let facet_requests = build_facet_requests(req, loaded_settings.as_deref());
    let distinct_count = resolve_distinct_count(req, loaded_settings.as_deref());
    let geo_params = req.build_geo_params();
    let optional_filter_groups = resolve_optional_filter_groups(req)?;
    let search_window = resolve_search_window(
        req,
        has_personalization && sort.is_none() && !geo_params.has_geo_filter(),
        geo_params.has_geo_filter(),
        optional_filter_groups.is_some(),
    );
    let typo_tolerance = resolve_typo_tolerance(req);
    let sum_or_filters_scores = req.sum_or_filters_scores.unwrap_or(false);
    let effective_enable_rules = req.enable_rules.or(loaded_settings
        .as_ref()
        .and_then(|settings| settings.enable_rules));
    let pagination_limited_exceeded = loaded_settings
        .as_ref()
        .is_some_and(|settings| req.pagination_offset() >= settings.pagination_limited_to as usize);
    let all_query_words_optional = apply_similar_query_override(req);
    normalize_query_languages(req);
    // Runs on the blocking search thread, never the runtime thread.
    let ctr_events = super::transforms::ctr_reranking_enabled(req, loaded_settings.as_deref())
        && state
            .analytics_engine
            .as_ref()
            .is_some_and(|engine| engine.has_event_files(effective_index));

    Ok(PreparedSearchParams {
        filter,
        sort,
        loaded_settings,
        effective_relevancy_strictness: req
            .relevancy_strictness
            .unwrap_or(DEFAULT_RELEVANCY_STRICTNESS),
        facet_requests,
        distinct_count,
        geo_params,
        hits_per_page: search_window.hits_per_page,
        fetch_limit: search_window.limit,
        fetch_offset: search_window.offset,
        typo_tolerance,
        optional_filter_groups,
        sum_or_filters_scores,
        effective_enable_rules,
        pagination_limited_exceeded,
        all_query_words_optional,
        should_window_for_personalization: search_window.should_window_for_personalization,
        is_hybrid_active: false, // set by execute_core_search
        ctr_events,
        requires_todays_ranking: has_personalization || ctr_events,
    })
}

/// Carries all state needed to run the synchronous search pipeline on a blocking
/// thread: resolved params, auth context, experiment/personalization/hybrid state.
struct SearchSyncContext {
    state: Arc<AppState>,
    index_name: String,
    effective_index: String,
    dictionary_application_id: String,
    req: SearchRequest,
    index_settings: Option<Arc<flapjack::index::settings::IndexSettings>>,
    secured_hits_per_page_cap: Option<usize>,
    can_see_unretrievable_attributes: bool,
    enqueue_time: Instant,
    query_id: Option<String>,
    assignment_query_id: String,
    experiment_ctx: Option<ExperimentContext>,
    personalization_ctx: Option<PersonalizationContext>,
    query_vector: Option<Vec<f32>>,
    hybrid_params: Option<super::hybrid::HybridParams>,
}

/// Top-level synchronous search orchestrator. Calls the extracted phase functions
/// in sequence, threading `PreparedSearchParams` and intermediate results between them.
fn search_single_sync(
    context: SearchSyncContext,
) -> Result<Json<serde_json::Value>, FlapjackError> {
    let SearchSyncContext {
        state,
        index_name,
        effective_index,
        dictionary_application_id,
        mut req,
        index_settings,
        secured_hits_per_page_cap,
        can_see_unretrievable_attributes,
        enqueue_time,
        query_id,
        assignment_query_id,
        experiment_ctx,
        personalization_ctx,
        query_vector,
        hybrid_params,
    } = context;

    // Keep both the native query and vector-only document fetches on the same
    // replacement generation. Ordinary and keyword-only requests keep their path.
    let snapshot_lock = if state.manager.ha_log().is_some() && query_vector.is_some() {
        // Cold recovery may apply a replacement. Finish it before taking a
        // read guard; later runtime reloads share the same tenant boundary.
        state.manager.get_or_load(&effective_index)?;
        #[cfg(all(feature = "fault-injection", feature = "vector-search"))]
        if std::env::var("FLAPJACK_HA_TEST_VECTOR_LOOKUP_PHASE")
            .is_ok_and(|phase| phase == "before-record-snapshot")
        {
            state
                .manager
                .vector_read_checkpoint_for_test("before-record-snapshot")?;
        }
        Some(state.manager.ha_record_snapshot_lock(&effective_index))
    } else {
        None
    };
    let _record_snapshot = snapshot_lock
        .as_ref()
        .map(|lock| {
            #[cfg(any(test, feature = "fault-injection"))]
            record_query_wait_checkpoint(lock)?;
            lock.read()
                .map_err(|_| FlapjackError::Io("HA record snapshot lock poisoned".into()))
        })
        .transpose()?;
    #[cfg(any(test, feature = "fault-injection"))]
    if snapshot_lock.is_some() {
        record_query_checkpoint()?;
    }

    let queue_wait = enqueue_time.elapsed();
    let start = Instant::now();

    let mut params = prepare_search_params(
        &state,
        &effective_index,
        &mut req,
        personalization_ctx.is_some(),
        index_settings,
    )?;

    let (mut result, experiment_ctx, is_interleaving) = execute_core_search(CoreSearchContext {
        state: &state,
        effective_index: &effective_index,
        dictionary_application_id: &dictionary_application_id,
        req: &req,
        params: &mut params,
        experiment_ctx,
        assignment_query_id: &assignment_query_id,
        hybrid_inputs: HybridSearchInputs {
            query_vector: &query_vector,
            hybrid_params: &hybrid_params,
        },
        secured_hits_per_page_cap,
    })?;

    let (search_phase_result, search_elapsed) =
        measure_search_phase(start, |search_phase_witness| -> Result<_, FlapjackError> {
            let fallback_message = apply_hybrid_fusion(
                &HybridFusionContext {
                    state: &state,
                    effective_index: &effective_index,
                    hybrid_inputs: HybridSearchInputs {
                        query_vector: &query_vector,
                        hybrid_params: &hybrid_params,
                    },
                    filter: params.filter.as_ref(),
                    hits_per_page: params.hits_per_page,
                    offset: req.pagination_offset(),
                    is_interleaving,
                    pagination_limited_exceeded: params.pagination_limited_exceeded,
                },
                &mut result,
            )?;

            let transform_outputs = apply_reranking_and_transforms(
                &mut result,
                TransformContext {
                    state: &state,
                    req: &req,
                    params: &params,
                    effective_index: &effective_index,
                    personalization_ctx: personalization_ctx.as_ref(),
                    is_interleaving,
                    search_phase_witness,
                },
            );

            Ok((fallback_message, transform_outputs))
        });
    let (fallback_message, transform_outputs) = search_phase_result?;

    let applied_relevancy_strictness = Some(params.effective_relevancy_strictness);
    let is_virtual_replica_search = resolve_search_target(&state, &effective_index)
        .settings_override
        .is_some();

    format_search_response(
        result,
        &req,
        &params,
        ResponseAssemblyContext {
            state: &state,
            index_name: &index_name,
            effective_index: &effective_index,
            queue_wait,
            search_elapsed,
            start,
            query_id,
            experiment_ctx,
            fallback_message,
            transform_outputs,
            can_see_unretrievable_attributes,
            applied_relevancy_strictness,
            is_virtual_replica_search,
        },
    )
}

#[cfg(any(test, feature = "fault-injection"))]
fn record_query_wait_checkpoint(lock: &std::sync::RwLock<()>) -> Result<(), FlapjackError> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    if path.with_extension("armed").exists()
        && matches!(lock.try_read(), Err(std::sync::TryLockError::WouldBlock))
    {
        std::fs::write(path.with_extension("waiting"), b"record snapshot blocked")?;
    }
    Ok(())
}

#[cfg(any(test, feature = "fault-injection"))]
fn record_query_checkpoint() -> Result<(), FlapjackError> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return Ok(());
    }
    std::fs::write(path.with_extension("reached"), b"record snapshot acquired")?;
    let deadline = Instant::now() + std::time::Duration::from_secs(120);
    while !path.with_extension("release").exists() {
        if Instant::now() >= deadline {
            return Err(FlapjackError::Io(
                "query checkpoint was not released".into(),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

/// Resolve the same physical/virtual settings as execution, before any embedding call.
pub(in crate::handlers) fn reject_forced_non_keyword(
    state: &Arc<AppState>,
    index: &str,
    req: &SearchRequest,
) -> Result<(), FlapjackError> {
    let target = resolve_search_target(state, index);
    let settings = target
        .settings_override
        .or_else(|| {
            state
                .manager
                .get_settings(&target.data_index)
                .map(|s| (*s).clone())
        })
        .unwrap_or_default();
    if req.hybrid.is_some()
        || super::request::resolve_search_mode(&req.mode, &settings)
            != flapjack::index::settings::IndexMode::KeywordSearch
    {
        return Err(FlapjackError::InvalidQuery(
            "Forced filters require keyword search".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod policy_read_tests {
    use super::*;

    #[tokio::test]
    async fn key_header_search_reuses_its_admitted_settings_policy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&tmp).build_shared();
        state.manager.create_tenant("second-read").unwrap();
        let path = tmp.path().join("second-read/settings.json");
        flapjack::index::settings::IndexSettings {
            unretrievable_attributes: Some(vec!["secret".into()]),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let first = state
            .manager
            .try_get_settings("second-read")
            .unwrap()
            .unwrap();
        assert_eq!(
            first.unretrievable_attributes.as_deref(),
            Some(["secret".to_string()].as_slice())
        );
        std::fs::write(&path, "{invalid").unwrap();
        state.manager.invalidate_settings_cache("second-read");
        let mut req = SearchRequest {
            hide_unretrievable: true,
            ..Default::default()
        };
        let params =
            prepare_search_params(&state, "second-read", &mut req, false, Some(first)).unwrap();
        assert_eq!(
            params
                .loaded_settings
                .unwrap()
                .unretrievable_attributes
                .as_deref(),
            Some(["secret".to_string()].as_slice())
        );
        assert!(
            state.manager.try_get_settings("second-read").is_err(),
            "the file is unreadable but the admitted policy is retained"
        );
    }
}
