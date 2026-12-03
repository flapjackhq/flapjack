//! Stub summary for settings.rs.
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::instrument::WithSubscriber;

pub(in crate::handlers) mod payload_merge;
mod replica_forwarding;
mod replica_population;
pub(crate) use replica_population::recover_settings_tasks;

use self::payload_merge::{log_embedder_changes, merge_settings_payload};
use self::replica_forwarding::forward_settings_to_replicas;
use super::replicas::{
    clear_removed_replica_primary_links, is_virtual_settings_only_index,
    persist_replica_primary_links,
};
use super::AppState;
use crate::error_response::HandlerError;
use crate::extractors::ValidatedIndexName;
use crate::security_audit::{
    emit_set_settings_action, Actor, AuditIndexName, Outcome, SettingsChangedFields, Target,
};
use flapjack::index::{
    replica::{validate_replicas, ReplicaEntry},
    settings::{IndexMode, IndexSettings, SemanticSearchSettings},
};
use flapjack::validate_index_name;

/// Deserializable payload for the `POST /1/indexes/{indexName}/settings` endpoint.
///
/// All fields are optional; only supplied fields are merged into the existing `IndexSettings`.
/// Unrecognized keys are captured in `other` via `#[serde(flatten)]` and reported as unsupported.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SetSettingsRequest {
    #[serde(rename = "attributesForFaceting")]
    pub attributes_for_faceting: Option<Vec<String>>,

    #[serde(rename = "searchableAttributes")]
    pub searchable_attributes: Option<Vec<String>>,

    #[serde(rename = "ranking")]
    pub ranking: Option<Vec<String>>,

    #[serde(rename = "customRanking")]
    pub custom_ranking: Option<Vec<String>>,

    #[serde(rename = "attributesToRetrieve")]
    pub attributes_to_retrieve: Option<Vec<String>>,

    #[serde(rename = "unretrievableAttributes")]
    pub unretrievable_attributes: Option<Vec<String>>,

    #[serde(rename = "attributesToHighlight")]
    pub attributes_to_highlight: Option<Vec<String>>,

    #[serde(rename = "attributesToSnippet")]
    pub attributes_to_snippet: Option<Vec<String>>,

    #[serde(rename = "highlightPreTag", skip_serializing_if = "Option::is_none")]
    pub highlight_pre_tag: Option<String>,

    #[serde(rename = "highlightPostTag", skip_serializing_if = "Option::is_none")]
    pub highlight_post_tag: Option<String>,

    #[serde(rename = "hitsPerPage", skip_serializing_if = "Option::is_none")]
    pub hits_per_page: Option<u32>,

    #[serde(
        rename = "minWordSizefor1Typo",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_word_size_for_1_typo: Option<u32>,

    #[serde(
        rename = "minWordSizefor2Typos",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_word_size_for_2_typos: Option<u32>,

    #[serde(rename = "maxValuesPerFacet", skip_serializing_if = "Option::is_none")]
    pub max_values_per_facet: Option<u32>,

    #[serde(rename = "paginationLimitedTo")]
    pub pagination_limited_to: Option<u32>,

    #[serde(rename = "attributeForDistinct")]
    pub attribute_for_distinct: Option<String>,

    pub distinct: Option<serde_json::Value>,

    #[serde(rename = "removeStopWords")]
    pub remove_stop_words: Option<flapjack::query::stopwords::RemoveStopWordsValue>,

    #[serde(rename = "ignorePlurals")]
    pub ignore_plurals: Option<flapjack::query::plurals::IgnorePluralsValue>,

    #[serde(rename = "queryLanguages")]
    pub query_languages: Option<Vec<String>>,

    #[serde(rename = "indexLanguages")]
    pub index_languages: Option<Vec<String>>,

    #[serde(rename = "queryType")]
    pub query_type: Option<String>,

    #[serde(
        rename = "exactOnSingleWordQuery",
        skip_serializing_if = "Option::is_none"
    )]
    pub exact_on_single_word_query: Option<String>,

    #[serde(
        rename = "removeWordsIfNoResults",
        skip_serializing_if = "Option::is_none"
    )]
    pub remove_words_if_no_results: Option<String>,

    #[serde(rename = "separatorsToIndex", skip_serializing_if = "Option::is_none")]
    pub separators_to_index: Option<String>,

    #[serde(
        rename = "alternativesAsExact",
        skip_serializing_if = "Option::is_none"
    )]
    pub alternatives_as_exact: Option<Vec<String>>,

    #[serde(rename = "optionalWords", skip_serializing_if = "Option::is_none")]
    pub optional_words: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedders: Option<HashMap<String, serde_json::Value>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<IndexMode>,

    #[serde(rename = "semanticSearch", skip_serializing_if = "Option::is_none")]
    pub semantic_search: Option<SemanticSearchSettings>,

    #[serde(
        rename = "enablePersonalization",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_personalization: Option<bool>,

    #[serde(rename = "renderingContent", skip_serializing_if = "Option::is_none")]
    pub rendering_content: Option<serde_json::Value>,

    #[serde(rename = "userData", skip_serializing_if = "Option::is_none")]
    pub user_data: Option<serde_json::Value>,

    #[serde(rename = "enableRules", skip_serializing_if = "Option::is_none")]
    pub enable_rules: Option<bool>,

    #[serde(
        rename = "advancedSyntaxFeatures",
        skip_serializing_if = "Option::is_none"
    )]
    pub advanced_syntax_features: Option<Vec<String>>,

    #[serde(rename = "sortFacetValuesBy", skip_serializing_if = "Option::is_none")]
    pub sort_facet_values_by: Option<String>,

    #[serde(
        rename = "snippetEllipsisText",
        skip_serializing_if = "Option::is_none"
    )]
    pub snippet_ellipsis_text: Option<String>,

    #[serde(
        rename = "restrictHighlightAndSnippetArrays",
        skip_serializing_if = "Option::is_none"
    )]
    pub restrict_highlight_and_snippet_arrays: Option<bool>,

    #[serde(rename = "minProximity", skip_serializing_if = "Option::is_none")]
    pub min_proximity: Option<u32>,

    #[serde(
        rename = "disableExactOnAttributes",
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_exact_on_attributes: Option<Vec<String>>,

    #[serde(
        rename = "replaceSynonymsInHighlight",
        skip_serializing_if = "Option::is_none"
    )]
    pub replace_synonyms_in_highlight: Option<bool>,

    #[serde(
        rename = "attributeCriteriaComputedByMinProximity",
        skip_serializing_if = "Option::is_none"
    )]
    pub attribute_criteria_computed_by_min_proximity: Option<bool>,

    #[serde(rename = "enableReRanking", skip_serializing_if = "Option::is_none")]
    pub enable_re_ranking: Option<bool>,

    #[serde(
        rename = "disableTypoToleranceOnWords",
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_typo_tolerance_on_words: Option<Vec<String>>,

    #[serde(
        rename = "disableTypoToleranceOnAttributes",
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_typo_tolerance_on_attributes: Option<Vec<String>>,

    #[serde(rename = "replicas", skip_serializing_if = "Option::is_none")]
    pub replicas: Option<Vec<String>>,

    #[serde(
        rename = "numericAttributesForFiltering",
        alias = "numericAttributesToIndex",
        skip_serializing_if = "Option::is_none"
    )]
    pub numeric_attributes_for_filtering: Option<Vec<String>>,

    /// Deprecated Algolia alias of `searchableAttributes`. Persisted verbatim with no
    /// runtime behavior so legacy client payloads and migrated settings round-trip.
    #[serde(rename = "attributesToIndex", skip_serializing_if = "Option::is_none")]
    pub attributes_to_index: Option<Vec<String>>,

    #[serde(
        rename = "allowCompressionOfIntegerArray",
        skip_serializing_if = "Option::is_none"
    )]
    pub allow_compression_of_integer_array: Option<bool>,

    #[serde(
        rename = "relevancyStrictness",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub relevancy_strictness: Option<u32>,

    #[serde(flatten)]
    pub other: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SetSettingsResponse {
    #[serde(rename = "updatedAt")]
    pub updated_at: String,

    #[serde(rename = "taskID")]
    pub task_id: i64,

    #[serde(rename = "unsupportedParams", skip_serializing_if = "Option::is_none")]
    pub unsupported_params: Option<Vec<String>>,
}

fn settings_file_path(base_path: &Path, index_name: &str) -> PathBuf {
    base_path.join(index_name).join("settings.json")
}

fn load_settings_or_default(settings_path: &Path) -> Result<IndexSettings, HandlerError> {
    if settings_path.exists() {
        // Persisted settings parse failures are internal corruption and must be 500s.
        IndexSettings::load(settings_path).map_err(|error| match error {
            flapjack::error::FlapjackError::Json(parse_error) => HandlerError::from(format!(
                "Failed to parse persisted settings file '{}': {}",
                settings_path.display(),
                parse_error
            )),
            other => HandlerError::from(other.to_string()),
        })
    } else {
        Ok(IndexSettings::default())
    }
}

fn unsupported_settings_params(payload: &SetSettingsRequest) -> Vec<String> {
    let mut unsupported = Vec::new();
    if let Some(other) = &payload.other {
        unsupported.extend(other.keys().cloned());
    }
    unsupported
}

macro_rules! push_changed_setting_names {
    ($target:ident, $payload:ident, $( $field:ident => $name:literal ),+ $(,)?) => {
        $(
            if $payload.$field.is_some() {
                $target.push($name);
            }
        )+
    };
}

#[allow(clippy::cognitive_complexity)] // The macro expands a flat field-presence table; splitting it would duplicate the canonical setting-name map.
fn settings_changed_fields(payload: &SetSettingsRequest) -> SettingsChangedFields {
    let mut names = Vec::new();
    push_changed_setting_names!(
        names,
        payload,
        attributes_for_faceting => "attributesForFaceting",
        searchable_attributes => "searchableAttributes",
        ranking => "ranking",
        custom_ranking => "customRanking",
        attributes_to_retrieve => "attributesToRetrieve",
        unretrievable_attributes => "unretrievableAttributes",
        attributes_to_highlight => "attributesToHighlight",
        attributes_to_snippet => "attributesToSnippet",
        highlight_pre_tag => "highlightPreTag",
        highlight_post_tag => "highlightPostTag",
        hits_per_page => "hitsPerPage",
        min_word_size_for_1_typo => "minWordSizefor1Typo",
        min_word_size_for_2_typos => "minWordSizefor2Typos",
        max_values_per_facet => "maxValuesPerFacet",
        pagination_limited_to => "paginationLimitedTo",
        attribute_for_distinct => "attributeForDistinct",
        distinct => "distinct",
        remove_stop_words => "removeStopWords",
        ignore_plurals => "ignorePlurals",
        query_languages => "queryLanguages",
        index_languages => "indexLanguages",
        query_type => "queryType",
        exact_on_single_word_query => "exactOnSingleWordQuery",
        remove_words_if_no_results => "removeWordsIfNoResults",
        separators_to_index => "separatorsToIndex",
        alternatives_as_exact => "alternativesAsExact",
        optional_words => "optionalWords",
        embedders => "embedders",
        mode => "mode",
        semantic_search => "semanticSearch",
        enable_personalization => "enablePersonalization",
        rendering_content => "renderingContent",
        user_data => "userData",
        enable_rules => "enableRules",
        advanced_syntax_features => "advancedSyntaxFeatures",
        sort_facet_values_by => "sortFacetValuesBy",
        snippet_ellipsis_text => "snippetEllipsisText",
        restrict_highlight_and_snippet_arrays => "restrictHighlightAndSnippetArrays",
        min_proximity => "minProximity",
        disable_exact_on_attributes => "disableExactOnAttributes",
        replace_synonyms_in_highlight => "replaceSynonymsInHighlight",
        attribute_criteria_computed_by_min_proximity => "attributeCriteriaComputedByMinProximity",
        enable_re_ranking => "enableReRanking",
        disable_typo_tolerance_on_words => "disableTypoToleranceOnWords",
        disable_typo_tolerance_on_attributes => "disableTypoToleranceOnAttributes",
        replicas => "replicas",
        numeric_attributes_for_filtering => "numericAttributesForFiltering",
        attributes_to_index => "attributesToIndex",
        allow_compression_of_integer_array => "allowCompressionOfIntegerArray",
        relevancy_strictness => "relevancyStrictness",
    );
    SettingsChangedFields::from_static_names(names)
}

fn document_indexing_settings_changed(
    previous_settings: &IndexSettings,
    next_settings: &IndexSettings,
) -> bool {
    previous_settings.attributes_for_faceting != next_settings.attributes_for_faceting
        || previous_settings.index_languages != next_settings.index_languages
}

pub(in crate::handlers) fn validate_exact_index_settings(
    index_name: &str,
    settings: &IndexSettings,
) -> Result<Vec<ReplicaEntry>, String> {
    validate_index_name(index_name).map_err(|error| error.to_string())?;
    if let Some(primary) = settings.primary.as_deref() {
        validate_index_name(primary).map_err(|error| error.to_string())?;
        if primary == index_name {
            return Err("an index cannot be its own primary".to_string());
        }
    }
    settings.validate_embedders()?;
    validate_replicas(index_name, settings.replicas.as_deref().unwrap_or_default())
        .map_err(|error| error.to_string())
}

async fn rebuild_documents_for_updated_settings(
    state: &AppState,
    index_name: &str,
    settings: &IndexSettings,
) -> Result<(), HandlerError> {
    let task = state.manager.rebuild_facets(index_name, settings.clone())?;
    state.manager.wait_for_facet_rebuild(&task.id).await?;
    Ok(())
}

/// Persist one complete settings snapshot and apply its semantic side effects
/// without emitting a destination settings oplog entry.
pub(in crate::handlers) async fn apply_exact_index_settings_no_oplog(
    state: &AppState,
    index_name: &str,
    settings: &IndexSettings,
    ensure_faceting_on_exact_reapply: bool,
) -> Result<(), HandlerError> {
    let validated_replicas =
        validate_exact_index_settings(index_name, settings).map_err(HandlerError::bad_request)?;
    let index_path = state.manager.base_path.join(index_name);
    let settings_path = settings_file_path(&state.manager.base_path, index_name);
    let settings_existed = settings_path.exists();
    let previous_settings = load_settings_or_default(&settings_path)?;
    let previous_replicas = previous_settings.replicas.clone();
    let indexing_changed = document_indexing_settings_changed(&previous_settings, settings);
    let indexing_rebuild_required =
        indexing_changed || (ensure_faceting_on_exact_reapply && settings_existed);
    let is_virtual_settings_only =
        settings.primary.is_some() && !index_path.join("meta.json").exists();

    if is_virtual_settings_only {
        std::fs::create_dir_all(&index_path)
            .map_err(|error| HandlerError::from(error.to_string()))?;
    } else {
        state
            .manager
            .create_tenant(index_name)
            .map_err(|error| HandlerError::from(error.to_string()))?;
    }

    // Reconcile replica links before replacing the primary's settings snapshot.
    // If a link write fails, the old replica list remains available for a safe retry.
    clear_removed_replica_primary_links(
        state,
        index_name,
        previous_replicas.as_deref(),
        &validated_replicas,
    )
    .map_err(|error| HandlerError::from(error.to_string()))?;
    persist_replica_primary_links(state, index_name, &validated_replicas)
        .map_err(|error| HandlerError::from(error.to_string()))?;

    if indexing_rebuild_required && !is_virtual_settings_only {
        rebuild_documents_for_updated_settings(state, index_name, settings).await?;
    }

    save_settings(settings, &settings_path)?;
    state.manager.invalidate_settings_cache(index_name);
    state.manager.invalidate_facet_cache(index_name);

    #[cfg(feature = "vector-search")]
    state.embedder_store.invalidate(index_name);

    Ok(())
}

/// Parse an optional boolean query parameter, defaulting to `false` when absent.
pub(super) fn parse_bool_query_param(
    query_params: &HashMap<String, String>,
    key: &str,
) -> Result<bool, HandlerError> {
    query_params
        .get(key)
        .map(|value| {
            value
                .parse::<bool>()
                .map_err(|_| HandlerError::bad_request(format!("{key} must be 'true' or 'false'")))
        })
        .transpose()
        .map(|value| value.unwrap_or(false))
}

struct SettingsMutationPlan {
    settings: IndexSettings,
    unsupported: Vec<String>,
    forward_to_replicas: bool,
    attributes_for_faceting_provided: bool,
    query_languages_provided: bool,
    index_languages_provided: bool,
}

async fn persist_settings_mutation(
    state: &AppState,
    index_name: &str,
    settings_path: &Path,
    plan: SettingsMutationPlan,
) -> Result<(), HandlerError> {
    debug_assert_eq!(
        settings_path,
        settings_file_path(&state.manager.base_path, index_name)
    );
    apply_exact_index_settings_no_oplog(state, index_name, &plan.settings, false).await?;

    finish_settings_mutation(state, index_name, plan).await
}

async fn finish_settings_mutation(
    state: &AppState,
    index_name: &str,
    plan: SettingsMutationPlan,
) -> Result<(), HandlerError> {
    if plan.forward_to_replicas {
        forward_settings_to_replicas(
            state,
            &plan.settings,
            plan.attributes_for_faceting_provided,
            plan.query_languages_provided,
            plan.index_languages_provided,
        )
        .await?;
    }

    state
        .manager
        .append_oplog(
            index_name,
            "settings",
            serde_json::to_value(&plan.settings).unwrap_or_default(),
        )
        .await
        .map_err(HandlerError::internal)?;
    Ok(())
}

fn settings_mutation_targets(
    state: &AppState,
    index: &str,
    next: &IndexSettings,
) -> Result<Vec<String>, HandlerError> {
    let previous = load_settings_or_default(&settings_file_path(&state.manager.base_path, index))?;
    let mut targets = vec![index.to_owned()];
    for settings in [&previous, next] {
        for replica in validate_replicas(index, settings.replicas.as_deref().unwrap_or_default())? {
            targets.push(replica.name().to_owned());
        }
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

fn background_settings_error(error: HandlerError) -> flapjack::FlapjackError {
    match error {
        HandlerError::Core(error) => error,
        HandlerError::Custom { message, .. } | HandlerError::Coded { message, .. } => {
            flapjack::FlapjackError::Io(message)
        }
    }
}

fn settings_mutation_plan(
    state: &AppState,
    index_name: &str,
    payload: SetSettingsRequest,
    forward_to_replicas: bool,
) -> Result<SettingsMutationPlan, HandlerError> {
    let index_path = state.manager.base_path.join(index_name);
    match std::fs::metadata(&index_path) {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(HandlerError::internal("index path is not a directory"))
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(HandlerError::internal(error))
        }
        _ => {}
    }
    if payload.relevancy_strictness.is_some() && !is_virtual_settings_only_index(state, index_name)
    {
        return Err(HandlerError::bad_request(
            "relevancyStrictness can only be set on virtual replica indices",
        ));
    }
    let unsupported = unsupported_settings_params(&payload);
    let attributes_for_faceting_provided = payload.attributes_for_faceting.is_some();
    let query_languages_provided = payload.query_languages.is_some();
    let index_languages_provided = payload.index_languages.is_some();
    let mut settings =
        load_settings_or_default(&settings_file_path(&state.manager.base_path, index_name))?;
    let previous = settings.clone();
    merge_settings_payload(&mut settings, payload, index_name)
        .map_err(|(status, message)| HandlerError::Custom { status, message })?;
    settings.restore_redacted_response_secrets(&previous);
    let replicas =
        validate_exact_index_settings(index_name, &settings).map_err(HandlerError::bad_request)?;
    replica_population::validate_standard_replica_ownership(state, index_name, &replicas)?;
    Ok(SettingsMutationPlan {
        settings,
        unsupported,
        forward_to_replicas,
        attributes_for_faceting_provided,
        query_languages_provided,
        index_languages_provided,
    })
}

/// Update the settings for the specified index.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/settings",
    tag = "settings",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = SetSettingsRequest, description = "Settings to update"),
    responses(
        (status = 200, description = "Settings updated successfully", body = SetSettingsResponse),
        (status = 400, description = "Invalid settings")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn set_settings(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
    Query(query_params): Query<HashMap<String, String>>,
    Json(payload): Json<SetSettingsRequest>,
) -> Result<impl IntoResponse, HandlerError> {
    if state.manager.ha_log().is_some() {
        crate::ha_log::admit_document_index(&state.manager, &index_name)?;
        let log = state.manager.ha_log().unwrap();
        let context = log
            .index_context(&index_name)
            .ok_or(flapjack::FlapjackError::WriteAckTimeout)?;
        // Reserve the original registration through validation and queue admission.
        let _admission = context.pin(&state.manager, log)?;
        if payload.replicas.is_some()
            || payload.embedders.is_some()
            || payload
                .other
                .as_ref()
                .is_some_and(|values| values.contains_key("primary"))
        {
            return Err(crate::ha_log::fixed_refusal());
        }
        let forward = parse_bool_query_param(&query_params, "forwardToReplicas")?;
        let plan = settings_mutation_plan(&state, &index_name, payload.clone(), forward)?;
        let unsupported = plan.unsupported;
        let owner = Arc::clone(&state);
        let name = index_name.clone();
        let task =
            state
                .manager
                .enqueue_ha_settings_operation(&index_name, move |target| async move {
                    let task = owner.manager.get_task(&target)?;
                    owner
                        .manager
                        .ha_log()
                        .ok_or(flapjack::FlapjackError::WriteAckTimeout)?
                        .task_published(&task)?;
                    #[cfg(any(test, feature = "fault-injection"))]
                    settings_handoff_checkpoint(&name).await?;
                    let (metadata, worker_done) = {
                        let log = owner
                            .manager
                            .ha_log()
                            .ok_or(flapjack::FlapjackError::WriteAckTimeout)?;
                        // Check the captured generation UNDER the canonical publication pin.
                        // Old queued work must never bind itself to a replacement identity.
                        let _admission = context.pin(&owner.manager, log)?;
                        log.task_published(&owner.manager.get_task(&target)?)?;
                        crate::ha_log::admit_document_index(&owner.manager, &name)?;
                        let plan = settings_mutation_plan(&owner, &name, payload, forward)
                            .map_err(background_settings_error)?;
                        let worker_done = owner.manager.ha_settings_worker_completion(&name)?;
                        let metadata = owner.manager.enqueue_ha_settings_metadata(
                            &name,
                            serde_json::to_value(plan.settings)?,
                            &target,
                        )?;
                        (metadata, worker_done)
                    };
                    #[cfg(any(test, feature = "fault-injection"))]
                    settings_completion_checkpoint(&name).await?;
                    owner
                        .manager
                        .finish_ha_settings_locally(
                            &metadata.id,
                            &target,
                            worker_done,
                            Some(&context),
                        )
                        .await
                })?;
        let response = SetSettingsResponse {
            task_id: task.numeric_id,
            updated_at: chrono::Utc::now().to_rfc3339(),
            unsupported_params: (!unsupported.is_empty()).then_some(unsupported),
        };
        let status = if response.unsupported_params.is_some() {
            StatusCode::MULTI_STATUS
        } else {
            StatusCode::OK
        };
        return Ok((status, Json(response)));
    }
    let changed_fields = settings_changed_fields(&payload);
    let forward = parse_bool_query_param(&query_params, "forwardToReplicas")?;
    let plan = settings_mutation_plan(&state, &index_name, payload.clone(), forward)?;
    // Link creation and removal also affect replicas when forwarding is off.
    let targets = settings_mutation_targets(&state, &index_name, &plan.settings)?;
    let epochs = targets
        .into_iter()
        .map(|name| {
            state
                .manager
                .observe_index_epoch(&name)
                .map(|epoch| (name, epoch))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let unsupported = plan.unsupported.clone();
    let recoverable = payload.replicas.as_ref().is_some_and(|entries| {
        !flapjack::index::replica::standard_replica_names(entries).is_empty()
    });
    let intent = replica_population::SettingsMutationIntent {
        index: index_name.clone(),
        payload,
        forward,
        epochs,
    };
    let durable_intent = serde_json::to_value(&intent).map_err(HandlerError::internal)?;
    let worker_state = Arc::clone(&state);
    let audit_target = Target::index_settings(&AuditIndexName::from_validated(&index_name));
    let worker_audit_target = audit_target.clone();
    let worker_changed_fields = changed_fields.clone();
    let operation = move |copy_task| {
        async move {
            let result =
                replica_population::execute_settings_mutation(&worker_state, intent, copy_task)
                    .await;
            emit_set_settings_action(
                Actor::admin_api_key(),
                worker_audit_target,
                if result.is_ok() {
                    Outcome::Success
                } else {
                    Outcome::Failure
                },
                worker_changed_fields,
                None,
            );
            result
        }
        .with_current_subscriber()
    };
    let admitted = if recoverable {
        state
            .manager
            .enqueue_recoverable_settings_operation(&index_name, durable_intent, |id| {
                operation(Some(id))
            })
    } else {
        state
            .manager
            .enqueue_index_operation(&index_name, operation(None))
    };
    let mutation_result = admitted
        .map(|task| {
            let response = SetSettingsResponse {
                updated_at: chrono::Utc::now().to_rfc3339(),
                task_id: task.numeric_id,
                unsupported_params: (!unsupported.is_empty()).then_some(unsupported),
            };
            let status = if response.unsupported_params.is_some() {
                StatusCode::MULTI_STATUS
            } else {
                StatusCode::OK
            };
            (status, Json(response))
        })
        .map_err(HandlerError::from);
    if mutation_result.is_err() {
        emit_set_settings_action(
            Actor::admin_api_key(),
            audit_target,
            Outcome::Failure,
            changed_fields,
            None,
        );
    }
    mutation_result
}

#[utoipa::path(
    put,
    path = "/1/indexes/{indexName}/settings",
    tag = "settings",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = SetSettingsRequest, description = "Settings to update"),
    responses(
        (status = 200, description = "Settings updated successfully", body = SetSettingsResponse),
        (status = 400, description = "Invalid settings")
    ),
    security(
        ("api_key" = [])
    )
)]
#[allow(dead_code)]
pub(crate) async fn set_settings_put_doc() {}

fn save_settings(settings: &IndexSettings, path: &Path) -> Result<(), HandlerError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| HandlerError::from(error.to_string()))?;
    }
    settings.save(path).map_err(|error| match error {
        flapjack::error::FlapjackError::Json(serialize_error) => HandlerError::from(format!(
            "Failed to serialize settings file '{}': {}",
            path.display(),
            serialize_error
        )),
        other => HandlerError::from(other.to_string()),
    })
}

pub(in crate::handlers) fn persist_index_settings(
    manager: &flapjack::IndexManager,
    index_name: &str,
    settings: &IndexSettings,
) -> Result<(), HandlerError> {
    let settings_path = settings_file_path(&manager.base_path, index_name);
    save_settings(settings, &settings_path)?;
    manager.invalidate_settings_cache(index_name);
    manager.invalidate_facet_cache(index_name);
    Ok(())
}

/// Get index settings
#[utoipa::path(
    get,
    path = "/1/indexes/{indexName}/settings",
    tag = "settings",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    responses(
        (status = 200, description = "Index settings", body = serde_json::Value),
        (status = 404, description = "Index not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn get_settings(
    State(state): State<Arc<AppState>>,
    ValidatedIndexName(index_name): ValidatedIndexName,
) -> Result<impl IntoResponse, HandlerError> {
    let settings_path = settings_file_path(&state.manager.base_path, &index_name);
    let settings = load_settings_or_default(&settings_path)?;

    Ok(Json(settings.redacted_for_response()))
}

/// Fault-only checkpoint before metadata handoff; ordinary requests do no I/O.
#[cfg(any(test, feature = "fault-injection"))]
pub(crate) async fn settings_handoff_checkpoint(index: &str) -> flapjack::error::Result<()> {
    if index != "docs" {
        return Ok(());
    }
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    std::fs::write(path.with_extension("reached"), b"ready\n")?;
    while !path.with_extension("release").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Pause only local fault tests after the metadata task is owned by its queue.
#[cfg(any(test, feature = "fault-injection"))]
async fn settings_completion_checkpoint(index: &str) -> flapjack::error::Result<()> {
    if index != "docs" {
        return Ok(());
    }
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_SETTINGS_COMPLETION_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    std::fs::write(path.with_extension("reached"), b"admitted\n")?;
    while !path.with_extension("release").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
