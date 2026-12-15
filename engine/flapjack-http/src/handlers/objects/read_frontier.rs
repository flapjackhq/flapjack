//! Miss-only HA frontier checks; one budget and proof per primary per request.
use super::*;
use flapjack::index::ha_log::{HaLog, ReadFrontierProof, WriterReadProof};

mod batch;
type LocalResult = Result<Option<Document>, FlapjackError>;

enum LocalRead {
    Ready(LocalResult),
    Missing(String),
}

#[derive(Default)]
pub(super) struct MissFrontiers {}

impl MissFrontiers {
    pub(super) async fn get(
        &mut self,
        state: &AppState,
        index: &str,
        id: &str,
        filter: Option<&flapjack::types::Filter>,
    ) -> LocalResult {
        match local_lookup(state, index, id, filter).await? {
            LocalRead::Ready(result) => result,
            LocalRead::Missing(primary) => {
                frontier_boundary(&primary, async {
                    let proof = fresh_proof(state, &primary).await?;
                    lookup_under_proof(state, &primary, index, id, filter, proof.as_ref())
                })
                .await
            }
        }
    }
}

async fn local_lookup(
    state: &AppState,
    index: &str,
    id: &str,
    filter: Option<&flapjack::types::Filter>,
) -> Result<LocalRead, FlapjackError> {
    let log = state.manager.ha_log();
    // Resolve/capture before the lookup, but retain errors for misses only:
    // local hits preserve their existing path and never need a proof.
    let primary = log.map(|log| {
        if log.contains_index(index) {
            Ok(Some(index.to_owned()))
        } else {
            state
                .manager
                .ha_replica_primary(index)
                .map(|primary| primary.filter(|name| log.contains_index(name)))
        }
    });
    let writer = log.and_then(|log| {
        primary
            .as_ref()?
            .as_ref()
            .ok()?
            .as_ref()
            .and_then(|primary| log.writer_read_proof(primary))
    });
    let first = get_document_for_key(state, index, id, filter);
    #[cfg(test)]
    super::super::read_frontier_tests::at(state, "first-object-lookup", 0).await;
    match &first {
        Ok(Some(_)) => return Ok(LocalRead::Ready(first)),
        Ok(None) | Err(FlapjackError::TenantNotFound(_) | FlapjackError::ObjectNotFound) => {}
        Err(_) => return Ok(LocalRead::Ready(first)),
    }
    let Some(log) = log else {
        return Ok(LocalRead::Ready(first));
    };
    let Some(primary) = primary.transpose()?.flatten() else {
        return Ok(LocalRead::Ready(first));
    };
    check_alias(state, &primary, index)?;
    if writer
        .as_ref()
        .is_some_and(|proof| proof.check(log).is_ok())
    {
        return Ok(LocalRead::Ready(first));
    }
    // Promotion after the first lookup must refresh under its new identity.
    if let Some(proof) = log.writer_read_proof(&primary) {
        return frontier_boundary(&primary, async {
            let document = refresh_writer(state, &primary, index, id, filter, &proof)?;
            Ok(LocalRead::Ready(Ok(document)))
        })
        .await;
    }
    Ok(LocalRead::Missing(primary))
}

fn check_alias(state: &AppState, primary: &str, index: &str) -> Result<(), FlapjackError> {
    if index != primary && state.manager.ha_replica_primary(index)?.as_deref() != Some(primary) {
        return Err(FlapjackError::IndexPaused(primary.into()));
    }
    Ok(())
}

fn refresh_writer(
    state: &AppState,
    primary: &str,
    index: &str,
    id: &str,
    filter: Option<&flapjack::types::Filter>,
    proof: &WriterReadProof,
) -> LocalResult {
    let log = state.manager.ha_log().unwrap();
    check_alias(state, primary, index)?;
    let result = get_document_for_key(state, index, id, filter);
    #[cfg(test)]
    let result = match super::super::read_frontier_tests::after_refresh(state, primary) {
        Some(error) => Err(error),
        None => result,
    };
    check_alias(state, primary, index)?;
    proof.check(log)?;
    result
}

async fn fresh_proof(
    state: &AppState,
    primary: &str,
) -> Result<Option<ReadFrontierProof>, FlapjackError> {
    proof_before(state, primary, HaLog::read_miss_deadline()).await
}

async fn proof_before(
    state: &AppState,
    primary: &str,
    deadline: tokio::time::Instant,
) -> Result<Option<ReadFrontierProof>, FlapjackError> {
    #[cfg(test)]
    super::super::read_frontier_tests::at(state, "before-miss-frontier", 0).await;
    state
        .manager
        .ha_log()
        .unwrap()
        .read_miss_frontier(primary, deadline)
        .await
}

fn lookup_under_proof(
    state: &AppState,
    primary: &str,
    index: &str,
    id: &str,
    filter: Option<&flapjack::types::Filter>,
    proof: Option<&ReadFrontierProof>,
) -> LocalResult {
    let Some(proof) = proof else {
        let proof = state
            .manager
            .ha_log()
            .unwrap()
            .writer_read_proof(primary)
            .ok_or_else(|| FlapjackError::IndexPaused(primary.into()))?;
        return refresh_writer(state, primary, index, id, filter, &proof);
    };
    let log = state.manager.ha_log().unwrap();
    let check_binding = || {
        check_alias(state, primary, index)?;
        proof.check(log)
    };
    check_binding()?;
    let result = get_document_for_key(state, index, id, filter);
    check_binding()?;
    result
}

// Sole error conversion for every post-proof section, including future errors.
// First-local-read results and unresolved names stay outside this boundary.
async fn frontier_boundary<T>(
    primary: &str,
    read: impl std::future::Future<Output = Result<T, FlapjackError>>,
) -> Result<T, FlapjackError> {
    read.await.map_err(|error| {
        // Existing canonical refusals keep the owner's bounded diagnostics.
        // A newly converted error emits its variant name only, never payload.
        if !matches!(error, FlapjackError::IndexPaused(_)) {
            let debug = format!("{error:?}");
            let kind = debug
                .split(['(', ' ', '{'])
                .next()
                .unwrap_or("FlapjackError");
            tracing::warn!(primary, error_kind = kind, "HA post-proof read failed");
        }
        FlapjackError::IndexPaused(primary.into())
    })
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::test_helpers::SharedLogBuffer;

    #[tokio::test]
    async fn read_frontier_arbitrary_post_proof_error_is_paused_and_kind_warned_once() {
        use tracing::instrument::WithSubscriber;
        let logs = SharedLogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(logs.clone())
            .finish();
        let result: Result<(), FlapjackError> = frontier_boundary("docs", async {
            Err(FlapjackError::Config("detail-not-for-log".into()))
        })
        .with_subscriber(subscriber)
        .await;
        assert!(matches!(result, Err(FlapjackError::IndexPaused(ref name)) if name == "docs"));
        let text = logs.contents();
        assert_eq!(text.matches("HA post-proof read failed").count(), 1);
        assert!(
            text.contains("Config"),
            "original error kind absent: {text}"
        );
        assert!(
            !text.contains("detail-not-for-log"),
            "error payload was logged"
        );
    }
}
