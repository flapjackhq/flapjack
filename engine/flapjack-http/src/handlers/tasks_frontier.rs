//! Bounded namespace resolution for HA task misses; never scan all indexes.
use super::*;

/// Pending is not an absence answer. Give native APPLY the remaining original
/// budget, then use its durable row if published; otherwise keep notPublished.
pub(super) async fn pending_after_apply(
    state: &AppState,
    index: &str,
    number: &str,
    deadline: tokio::time::Instant,
) -> Result<Json<AlgoliaTaskResponse>, HandlerError> {
    use flapjack::index::ha_log::task_numbers::HaTaskRead;
    let log = state.manager.ha_log().unwrap();
    let read = if log.wait_task_apply(index, deadline).await {
        tokio::time::timeout_at(
            deadline,
            log.client_task_after_restart(&state.manager, index, number),
        )
        .await
        .ok()
    } else {
        None
    };
    let source_seq = match read {
        Some(HaTaskRead::Published(seq)) => Some(seq),
        _ => None,
    };
    Ok(Json(AlgoliaTaskResponse {
        status: if source_seq.is_some() {
            "published"
        } else {
            "notPublished"
        }
        .into(),
        pending_task: source_seq.is_none(),
        source_seq,
        rejected_count: None,
    }))
}

pub(super) fn number_for_index(index: &str, id: &str) -> Option<String> {
    let number = if let Some(canonical) = id.strip_prefix("task_") {
        let (owner, number) = canonical.rsplit_once('_')?;
        if owner != index {
            return None;
        }
        number
    } else {
        id
    };
    (number.parse::<i64>().ok()? > 0).then(|| number.to_owned())
}

pub(super) async fn global_miss(
    state: &AppState,
    key: &RequestKey,
    id: String,
) -> Result<Json<AlgoliaTaskResponse>, HandlerError> {
    let log = state.manager.ha_log().unwrap();
    if let Some(canonical) = id.strip_prefix("task_") {
        if let Some((owner, _)) = canonical.rsplit_once('_') {
            if flapjack::validate_index_name(owner).is_ok()
                && log.contains_index(owner)
                && key.allows_index(owner)
                && number_for_index(owner, &id).is_some()
            {
                return ha_client_task_after_restart(state, owner, id.clone()).await;
            }
        }
        return Err(FlapjackError::TaskNotFound(id).into());
    }
    if id.parse::<i64>().ok().is_none_or(|number| number <= 0) {
        return Err(FlapjackError::TaskNotFound(id).into());
    }
    // Preserve the existing local writer-only numeric namespace. No historical
    // row is promoted to a global numeric alias and no remote fan-out occurs.
    Err(FlapjackError::TaskNotFound(id).into())
}
