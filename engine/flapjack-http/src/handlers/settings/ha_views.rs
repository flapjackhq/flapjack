//! Build one complete primary settings row for a primary or one of its HA views.
use super::*;

pub(super) fn primary(state: &AppState, requested: &str) -> Result<String, HandlerError> {
    Ok(state
        .manager
        .ha_replica_primary(requested)?
        .unwrap_or_else(|| requested.to_owned()))
}

pub(super) fn plan(
    state: &AppState,
    requested: &str,
    payload: SetSettingsRequest,
    forward: bool,
) -> Result<(String, SettingsMutationPlan), HandlerError> {
    let primary = primary(state, requested)?;
    if primary != requested && payload.replicas.is_some() {
        return Err(HandlerError::bad_request(
            "An HA replica cannot have replicas",
        ));
    }
    let mut plan = settings_mutation_plan(state, requested, payload.clone(), forward)?;
    if primary != requested {
        let mut parent = state
            .manager
            .get_settings(&primary)
            .ok_or_else(|| HandlerError::not_found("Primary settings not found"))?
            .as_ref()
            .clone();
        let view = parent
            .ha_replica_settings
            .as_mut()
            .and_then(|views| views.get_mut(requested))
            .ok_or_else(|| HandlerError::not_found("HA replica is detached"))?;
        *view = plan.settings;
        plan.settings = state
            .manager
            .prepare_ha_replica_settings(&primary, parent)?;
    } else if forward {
        let mut changes = payload;
        changes.replicas = None;
        if let Some(views) = plan.settings.ha_replica_settings.as_mut() {
            for (name, child) in views {
                let previous = child.clone();
                merge_settings_payload(child, changes.clone(), name)
                    .map_err(|(status, message)| HandlerError::Custom { status, message })?;
                child.restore_redacted_response_secrets(&previous);
                validate_exact_index_settings(name, child).map_err(HandlerError::bad_request)?;
            }
        }
        plan.settings = state
            .manager
            .prepare_ha_replica_settings(&primary, plan.settings)?;
    }
    Ok((primary, plan))
}

pub(super) async fn set_settings(
    state: Arc<AppState>,
    index_name: String,
    query_params: HashMap<String, String>,
    payload: SetSettingsRequest,
    key: crate::auth::RequestKey,
) -> Result<(StatusCode, Json<SetSettingsResponse>), HandlerError> {
    // A registered primary must reach write admission before the serving-read
    // classifier can refuse its held generation. Views still resolve to their
    // canonical primary before admission.
    let primary = if state
        .manager
        .ha_log()
        .is_some_and(|log| log.contains_index(&index_name))
    {
        index_name.clone()
    } else {
        self::primary(&state, &index_name)?
    };
    crate::ha_log::admit_document_index(&state.manager, &primary)?;
    let log = state.manager.ha_log().unwrap();
    let context = log
        .index_context(&primary)
        .ok_or(flapjack::FlapjackError::WriteAckTimeout)?;
    // Reserve the original registration through validation and queue admission.
    let _admission = context.pin(&state.manager, log)?;
    let replica_authorized_names =
        replica_population::admit_replica_scope(&state, &primary, &payload, &key)?;
    if payload.replicas.as_ref().is_some_and(|entries| {
        entries.iter().any(|entry| {
            matches!(
                flapjack::index::replica::parse_replica_entry(entry),
                Ok(ReplicaEntry::Virtual(_))
            )
        })
    }) || payload.embedders.is_some()
        || payload
            .other
            .as_ref()
            .is_some_and(|values| values.contains_key("primary"))
    {
        return Err(crate::ha_log::fixed_refusal());
    }
    let forward = parse_bool_query_param(&query_params, "forwardToReplicas")?;
    let (planned_primary, plan) = self::plan(&state, &index_name, payload.clone(), forward)?;
    if planned_primary != primary {
        return Err(flapjack::FlapjackError::WriteAckTimeout.into());
    }
    let unsupported = plan.unsupported;
    let owner = Arc::clone(&state);
    let name = primary.clone();
    let requested = index_name.clone();
    let task = state
        .manager
        .enqueue_ha_settings_operation(&primary, move |target| async move {
            let task = owner.manager.get_task(&target)?;
            owner
                .manager
                .ha_log()
                .ok_or(flapjack::FlapjackError::WriteAckTimeout)?
                .task_published(&task)?;
            #[cfg(any(test, feature = "fault-injection"))]
            settings_handoff_checkpoint(&name).await?;
            let (settings_payload, worker_done) = {
                let log = owner
                    .manager
                    .ha_log()
                    .ok_or(flapjack::FlapjackError::WriteAckTimeout)?;
                // Check the captured generation UNDER the canonical publication pin.
                // Old queued work must never bind itself to a replacement identity.
                let _admission = context.pin(&owner.manager, log)?;
                log.task_published(&owner.manager.get_task(&target)?)?;
                crate::ha_log::check_document_index(&owner.manager, &name)?;
                let previous =
                    load_request_settings(&owner, &name).map_err(background_settings_error)?;
                replica_population::check_replica_scope(
                    &name,
                    &previous,
                    &payload,
                    &replica_authorized_names,
                )
                .map_err(background_settings_error)?;
                let (planned_primary, plan) = self::plan(&owner, &requested, payload, forward)
                    .map_err(background_settings_error)?;
                if planned_primary != name {
                    return Err(flapjack::FlapjackError::WriteAckTimeout);
                }
                let worker_done = owner.manager.ha_settings_worker_completion(&name)?;
                (serde_json::to_value(plan.settings)?, worker_done)
            };
            // Revalidate the client generation after reserving capacity. The
            // planning pin above ends before the capacity wait begins.
            let metadata = owner
                .manager
                .enqueue_ha_settings_metadata(&name, settings_payload, &target)
                .await?;
            #[cfg(any(test, feature = "fault-injection"))]
            settings_completion_checkpoint(&name).await?;
            owner
                .manager
                .finish_ha_settings_locally(&metadata.id, &target, worker_done, Some(&context))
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
    Ok((status, Json(response)))
}
