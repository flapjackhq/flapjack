//! Replayable replica topology changes on the existing settings task queue.
use super::*;
use flapjack::index::manager::{publication::PublicationEpoch, settings_tasks::SettingsTaskRecord};
use flapjack::{FlapjackError, TaskStatus};

#[derive(Serialize, Deserialize)]
pub(super) struct SettingsMutationIntent {
    pub index: String,
    pub payload: SetSettingsRequest,
    pub forward: bool,
    pub epochs: Vec<(String, PublicationEpoch)>,
    #[serde(default)]
    pub replica_authorized_names: Vec<String>,
}

/// Only explicit topology changes require authority over a replica. Existing
/// mirroring is an effect of writing the primary, not a new client target.
fn topology_entries(
    index: &str,
    previous: &IndexSettings,
    payload: &SetSettingsRequest,
) -> Result<(Vec<ReplicaEntry>, Vec<ReplicaEntry>), HandlerError> {
    let old = validate_replicas(index, previous.replicas.as_deref().unwrap_or_default())?;
    let new = validate_replicas(
        index,
        payload
            .replicas
            .as_deref()
            .unwrap_or_else(|| previous.replicas.as_deref().unwrap_or_default()),
    )?;
    Ok((old, new))
}

pub(super) fn admit_replica_scope(
    state: &AppState,
    index: &str,
    payload: &SetSettingsRequest,
    key: &crate::auth::RequestKey,
) -> Result<Vec<String>, HandlerError> {
    let previous = load_request_settings(state, index)?;
    let (old, new) = topology_entries(index, &previous, payload)?;
    key.require_indexes(
        flapjack::index::replica::changed_replica_entries(&old, &new).map(ReplicaEntry::name),
    )?;
    // Capture finite names, never a key or a pattern. The worker checks its
    // actual topology against this set before changing any setting.
    let mut admitted = old
        .iter()
        .chain(&new)
        .filter(|entry| key.allows_index(entry.name()))
        .map(|entry| entry.name().to_owned())
        .collect::<Vec<_>>();
    admitted.sort();
    admitted.dedup();
    Ok(admitted)
}

pub(super) fn check_replica_scope(
    index: &str,
    previous: &IndexSettings,
    payload: &SetSettingsRequest,
    admitted: &[String],
) -> Result<(), HandlerError> {
    let (old, new) = topology_entries(index, previous, payload)?;
    if flapjack::index::replica::changed_replica_entries(&old, &new)
        .any(|entry| !admitted.iter().any(|name| name == entry.name()))
    {
        return Err(HandlerError::bad_request(
            "Replica topology changed beyond admitted scope",
        ));
    }
    Ok(())
}

pub(super) fn validate_standard_replica_ownership(
    state: &AppState,
    primary: &str,
    replicas: &[ReplicaEntry],
) -> Result<(), HandlerError> {
    for replica in replicas.iter().filter(|replica| replica.is_standard()) {
        let settings = load_settings_or_default(&settings_file_path(
            &state.manager.base_path,
            replica.name(),
        ))?;
        if settings
            .primary
            .as_deref()
            .is_some_and(|owner| owner != primary)
        {
            return Err(HandlerError::bad_request(
                "A replica index is already replica of another index",
            ));
        }
        if settings
            .replicas
            .as_ref()
            .is_some_and(|children| !children.is_empty())
        {
            return Err(HandlerError::bad_request(
                "A replica index is already a primary",
            ));
        }
    }
    Ok(())
}

pub(super) async fn execute_settings_mutation(
    state: &AppState,
    intent: SettingsMutationIntent,
    copy_task: Option<i64>,
) -> flapjack::Result<()> {
    let SettingsMutationIntent {
        index,
        payload,
        forward,
        epochs,
        replica_authorized_names,
    } = intent;
    let guards = epochs
        .iter()
        .map(|(name, epoch)| state.manager.guard_index_epoch(name, *epoch))
        .collect::<flapjack::Result<Vec<_>>>()?;
    let path = settings_file_path(&state.manager.base_path, &index);
    let previous = load_settings_or_default(&path).map_err(background_settings_error)?;
    check_replica_scope(&index, &previous, &payload, &replica_authorized_names)
        .map_err(background_settings_error)?;
    let plan = settings_mutation_plan(state, &index, payload, forward)
        .map_err(background_settings_error)?;
    if settings_mutation_targets(state, &index, &plan.settings)
        .map_err(background_settings_error)?
        .iter()
        .any(|name| !epochs.iter().any(|(target, _)| target == name))
    {
        return Err(FlapjackError::Io(
            "replica topology changed while settings task was queued".into(),
        ));
    }
    log_embedder_changes(&previous.embedders, &plan.settings);
    let previous_standard = flapjack::index::replica::standard_replica_names(
        previous.replicas.as_deref().unwrap_or_default(),
    );
    let next = validate_exact_index_settings(&index, &plan.settings)
        .map_err(FlapjackError::InvalidQuery)?;
    let added = next
        .iter()
        .filter(|entry| {
            entry.is_standard() && !previous_standard.iter().any(|name| name == entry.name())
        })
        .map(|entry| entry.name().to_string())
        .collect::<Vec<_>>();
    if added.is_empty() {
        return persist_settings_mutation(state, &index, &path, plan)
            .await
            .map_err(background_settings_error);
    }
    let copy_task = copy_task
        .ok_or_else(|| FlapjackError::Io("replica copy has no durable settings task".into()))?;
    // Activate non-topology settings using #183's ordered facet barrier first.
    // Keep the old replica list until every destination is completely built.
    let mut intermediate = plan.settings.clone();
    intermediate.replicas = previous.replicas.clone();
    apply_exact_index_settings_no_oplog(
        state,
        &index,
        &intermediate,
        false,
        flapjack::index::manager::CreateCause::WriteTarget,
    )
    .await
    .map_err(background_settings_error)?;
    drop(guards);
    state
        .manager
        .populate_standard_replicas(&index, &added, &epochs, copy_task, || {
            clear_removed_replica_primary_links(
                state,
                &index,
                previous.replicas.as_deref(),
                &next,
            )?;
            for replica in &next {
                std::fs::create_dir_all(state.manager.base_path.join(replica.name()))?;
                super::super::replicas::persist_replica_primary_link_with_settings(
                    &state.manager,
                    &index,
                    replica,
                    None,
                )?;
            }
            persist_index_settings(&state.manager, &index, &plan.settings)
                .map_err(background_settings_error)
        })
        .await?;
    finish_settings_mutation(state, &index, plan)
        .await
        .map_err(background_settings_error)
}

/// Replay before opening the listener; the original task ID survives a restart.
pub(crate) async fn recover_settings_tasks(
    state: &AppState,
    records: Vec<SettingsTaskRecord>,
) -> flapjack::Result<()> {
    for record in records {
        state.manager.restore_settings_task(&record);
        if matches!(
            record.task.status,
            TaskStatus::Succeeded | TaskStatus::Failed(_)
        ) {
            continue;
        }
        if record.intent["operation"] == "move" {
            crate::handlers::indices::run_pending_move(state, record, None).await?;
            continue;
        }
        let intent: SettingsMutationIntent = serde_json::from_value(record.intent.clone())?;
        if intent.index != record.tenant {
            return Err(FlapjackError::Io("settings task target mismatch".into()));
        }
        let status =
            match execute_settings_mutation(state, intent, Some(record.task.numeric_id)).await {
                Ok(()) => TaskStatus::Succeeded,
                Err(error) => TaskStatus::Failed(error.to_string()),
            };
        state
            .manager
            .finish_recovered_settings_task(&record, status)?;
    }
    // Every move is terminal now: index request ids, drop expired moves.
    state.manager.load_move_requests()
}
