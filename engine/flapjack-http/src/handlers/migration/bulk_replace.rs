//! Admin-only node-local NDJSON bulk replacement.

use super::bulk_build::BulkBuildService;
use super::spool::{
    AsyncMigrationPublicationSemantic, MigrationImportOutcome, MigrationPhase,
    ResourceDenominators, SpoolLimits, SpoolStore,
};
use super::{
    authenticated_owner_identity, cancel_source_migration, get_source_migration_status, import,
    migration_capacity_exhausted, spool_error, AsyncMigrationDisposition, AsyncMigrationPhase,
    AsyncMigrationStatusResponse, MigrateError, MigrationPublicationMode, MigrationTopology,
};
use crate::auth::AuthenticatedAppId;
use crate::error_response::json_error_parts;
use crate::handlers::AppState;
use axum::body::Body;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{header::CONTENT_LENGTH, HeaderMap, StatusCode};
use axum::Json;
use flapjack::validate_index_name;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio_stream::StreamExt;
use utoipa::ToSchema;
use uuid::Uuid;

pub(crate) const BULK_REPLACE_MAX_BYTES_ENV: &str = "FLAPJACK_BULK_REPLACE_MAX_BYTES";
const BULK_REPLACE_PAGE_DOCUMENTS: usize = 500;
const BULK_REPLACE_PAGE_BYTES: usize = 1024 * 1024;
const BULK_REPLACE_TOO_LARGE_MESSAGE: &str =
    "Bulk replacement payload exceeds the configured limit";
const HA_UNSUPPORTED_MESSAGE: &str =
    "Migration is only supported when no replication peers are configured";

#[derive(Debug, Deserialize)]
pub struct BulkReplaceQuery {
    #[serde(rename = "indexName")]
    index_name: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BulkReplaceReceipt {
    #[serde(rename = "jobID")]
    job_id: Uuid,
    target_index: String,
    topology: MigrationTopology,
    phase: AsyncMigrationPhase,
    disposition: AsyncMigrationDisposition,
}

/// Admit a node-local atomic replacement from an NDJSON request body.
#[utoipa::path(
    post,
    path = "/1/migrations/bulk-replace",
    tag = "migration",
    params(
        ("indexName" = String, Query, description = "Target index to replace atomically")
    ),
    request_body(
        content = String,
        content_type = "application/x-ndjson",
        description = "One JSON object per line; every object requires a non-empty objectID"
    ),
    responses(
        (status = 202, description = "Node-local bulk replacement job admitted", body = BulkReplaceReceipt),
        (status = 400, description = "Invalid target index or NDJSON document"),
        (status = 403, description = "Missing, invalid, or non-admin API key"),
        (status = 413, description = "Bulk replacement payload exceeds the configured limit"),
        (status = 429, description = "Migration job capacity is exhausted"),
        (status = 503, description = "Bulk replacement is unavailable while replication peers are configured")
    ),
    security(("api_key" = []))
)]
pub async fn submit_bulk_replace_http(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedAppId(authenticated_app_id)): Extension<AuthenticatedAppId>,
    Extension(mutation_permit): Extension<crate::pause_registry::MutationPermit>,
    headers: HeaderMap,
    Query(query): Query<BulkReplaceQuery>,
    body: Body,
) -> Result<(StatusCode, Json<BulkReplaceReceipt>), MigrateError> {
    validate_index_name(&query.index_name)
        .map_err(|error| json_error_parts(StatusCode::BAD_REQUEST, error.to_string()))?;
    if state
        .replication_manager
        .as_ref()
        .is_some_and(|manager| manager.peer_count() > 0)
    {
        return Err(crate::error_response::json_error_parts_with_code(
            StatusCode::SERVICE_UNAVAILABLE,
            "migration_ha_unsupported",
            HA_UNSUPPORTED_MESSAGE,
        ));
    }

    // Refusing an oversized declaration here avoids wasted spool I/O. The streaming admission
    // remains the authoritative runtime cap for missing, malformed, or dishonest declarations.
    if headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|declared_bytes| declared_bytes > state.bulk_replace_max_bytes)
    {
        return Err(json_error_parts(
            StatusCode::PAYLOAD_TOO_LARGE,
            BULK_REPLACE_TOO_LARGE_MESSAGE,
        ));
    }

    let staging_baseline = state
        .manager
        .capture_replacement_staging_baseline(&query.index_name)
        .await
        .map_err(super::bulk_build::flapjack_error)?;
    // The original cut owns whether this is a new target, not a later path
    // probe that could race with the customer's first write.
    let publication_semantic = if staging_baseline.destination_was_absent() {
        AsyncMigrationPublicationSemantic::CreateOnly
    } else {
        AsyncMigrationPublicationSemantic::ReplaceExisting
    };
    let publication_mode = MigrationPublicationMode::ReplaceExisting { staging_baseline };
    let permit = state
        .migration_runner
        .acquire_bulk_replace_permit()
        .map_err(|_| migration_capacity_exhausted())?;
    let owner = authenticated_owner_identity(authenticated_app_id, &headers);
    let spool = import::spool_for_manager(&state.manager)?;
    let job_uuid = Uuid::new_v4();
    let phase = spool
        .create_bulk_replace_admission_for_owner(
            job_uuid,
            &query.index_name,
            &owner,
            publication_semantic,
        )
        .map_err(spool_error)?;

    let admitted =
        admit_streamed_payload(&spool, job_uuid, state.bulk_replace_max_bytes, body).await;
    if let Err(error) = admitted {
        let _ = spool.fail_migration(job_uuid);
        let _ = spool.delete_job_if_terminal(job_uuid);
        return Err(error);
    }

    let target_index = query.index_name;
    state.migration_runner.spawn_bulk_replace(
        job_uuid,
        target_index.clone(),
        publication_mode,
        permit,
        mutation_permit,
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(BulkReplaceReceipt {
            job_id: job_uuid,
            target_index,
            topology: MigrationTopology::SingleNodeOnly,
            phase: phase.phase.into(),
            disposition: phase.disposition.into(),
        }),
    ))
}

/// Return durable status for a node-local bulk replacement job.
#[utoipa::path(
    get,
    path = "/1/migrations/bulk-replace/{job_id}",
    tag = "migration",
    params(
        ("job_id" = Uuid, Path, description = "Bulk replacement job UUID")
    ),
    responses(
        (status = 200, description = "Durable bulk replacement job status", body = AsyncMigrationStatusResponse),
        (status = 400, description = "Invalid bulk replacement job UUID"),
        (status = 404, description = "No owned durable migration record is retained for the UUID"),
        (status = 500, description = "Migration status record could not be read")
    ),
    security(("api_key" = []))
)]
pub async fn get_bulk_replace_status_http(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedAppId(authenticated_app_id)): Extension<AuthenticatedAppId>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Json<AsyncMigrationStatusResponse>, MigrateError> {
    get_source_migration_status(
        state,
        authenticated_owner_identity(authenticated_app_id, &headers),
        job_id,
        None,
    )
    .await
}

/// Request cooperative cancellation of a node-local bulk replacement job.
#[utoipa::path(
    post,
    path = "/1/migrations/bulk-replace/{job_id}/cancel",
    tag = "migration",
    params(
        ("job_id" = Uuid, Path, description = "Bulk replacement job UUID")
    ),
    responses(
        (status = 202, description = "Durable bulk replacement status after cancellation request", body = AsyncMigrationStatusResponse),
        (status = 400, description = "Invalid bulk replacement job UUID"),
        (status = 404, description = "No owned durable migration record is retained for the UUID"),
        (status = 409, description = "Cancellation arrived after the publication commit boundary"),
        (status = 500, description = "Migration cancellation could not be persisted")
    ),
    security(("api_key" = []))
)]
pub async fn cancel_bulk_replace_http(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedAppId(authenticated_app_id)): Extension<AuthenticatedAppId>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<(StatusCode, Json<AsyncMigrationStatusResponse>), MigrateError> {
    let response = cancel_source_migration(
        state,
        authenticated_owner_identity(authenticated_app_id, &headers),
        job_id,
        None,
    )
    .await?;
    Ok((StatusCode::ACCEPTED, response))
}

async fn admit_streamed_payload(
    spool: &SpoolStore,
    job_uuid: Uuid,
    max_bytes: u64,
    body: Body,
) -> Result<(), MigrateError> {
    let limits = SpoolLimits::default();
    let provisional_digest = hex::encode(Sha256::digest(job_uuid.as_bytes()));
    spool
        .create_export(
            job_uuid,
            &provisional_digest,
            ResourceDenominators {
                settings: 1,
                documents: limits.max_items_per_resource,
                rules: 0,
                synonyms: 0,
                config: 0,
            },
        )
        .map_err(spool_error)?;

    let settings = b"{}";
    spool
        .commit_settings_once(job_uuid, settings, &hex::encode(Sha256::digest(settings)))
        .map_err(spool_error)?;
    let mut stream = NdjsonSpoolStream::new(spool, job_uuid, max_bytes);
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        stream.push(&chunk.map_err(|_| internal_error())?)?;
    }
    let (document_count, source_digest) = stream.finish()?;
    spool
        .seal_bulk_replace_export(job_uuid, &source_digest, document_count)
        .map_err(spool_error)?;
    spool
        .complete_documents(job_uuid, document_count, &source_digest)
        .map_err(spool_error)?;
    let empty_digest = hex::encode(Sha256::digest([]));
    spool
        .complete_rules(job_uuid, 0, &empty_digest)
        .map_err(spool_error)?;
    spool
        .complete_synonyms(job_uuid, 0, &empty_digest)
        .map_err(spool_error)?;
    spool.accept_export(job_uuid).map_err(spool_error)
}

struct NdjsonSpoolStream<'a> {
    spool: &'a SpoolStore,
    job_uuid: Uuid,
    max_bytes: u64,
    received_bytes: u64,
    pending: Vec<u8>,
    page: Vec<Value>,
    page_bytes: usize,
    document_count: u64,
    source_hasher: Sha256,
}

impl<'a> NdjsonSpoolStream<'a> {
    fn new(spool: &'a SpoolStore, job_uuid: Uuid, max_bytes: u64) -> Self {
        Self {
            spool,
            job_uuid,
            max_bytes,
            received_bytes: 0,
            pending: Vec::new(),
            page: Vec::new(),
            page_bytes: 0,
            document_count: 0,
            source_hasher: Sha256::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<(), MigrateError> {
        self.received_bytes = self.received_bytes.saturating_add(chunk.len() as u64);
        if self.received_bytes > self.max_bytes {
            return Err(json_error_parts(
                StatusCode::PAYLOAD_TOO_LARGE,
                BULK_REPLACE_TOO_LARGE_MESSAGE,
            ));
        }
        self.pending.extend_from_slice(chunk);
        while let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line = self.pending.drain(..=newline).collect::<Vec<_>>();
            self.push_line(&line[..line.len() - 1])?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(u64, String), MigrateError> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.push_line(&line)?;
        }
        self.commit_page()?;
        Ok((
            self.document_count,
            hex::encode(self.source_hasher.finalize()),
        ))
    }

    fn push_line(&mut self, line: &[u8]) -> Result<(), MigrateError> {
        let line = trim_ascii(line);
        if line.is_empty() {
            return Ok(());
        }
        let value: Value = serde_json::from_slice(line).map_err(|_| {
            json_error_parts(
                StatusCode::BAD_REQUEST,
                "Bulk replacement body must be NDJSON",
            )
        })?;
        let has_object_id = value
            .get("objectID")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .is_some();
        if !has_object_id {
            return Err(json_error_parts(
                StatusCode::BAD_REQUEST,
                "Every bulk replacement document must have a non-empty objectID",
            ));
        }
        self.source_hasher.update(line);
        self.source_hasher.update(b"\n");
        self.page_bytes += line.len();
        self.document_count += 1;
        self.page.push(value);
        if self.page.len() >= BULK_REPLACE_PAGE_DOCUMENTS
            || self.page_bytes >= BULK_REPLACE_PAGE_BYTES
        {
            self.commit_page()?;
        }
        Ok(())
    }

    fn commit_page(&mut self) -> Result<(), MigrateError> {
        if self.page.is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&self.page).map_err(|_| internal_error())?;
        let ids = self
            .page
            .iter()
            .map(|value| value["objectID"].as_str().expect("validated objectID"))
            .collect::<Vec<_>>();
        self.spool
            .commit_document_page_with_ids(self.job_uuid, &bytes, &ids)
            .map_err(spool_error)?;
        self.page.clear();
        self.page_bytes = 0;
        Ok(())
    }
}

pub(crate) fn configured_bulk_cap(default: u64) -> Result<u64, String> {
    match std::env::var(BULK_REPLACE_MAX_BYTES_ENV) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| "Bulk replacement byte limit is invalid".to_string()),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("Bulk replacement byte limit is not valid unicode".to_string())
        }
    }
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

pub(super) async fn run_bulk_replace(
    manager: &Arc<flapjack::IndexManager>,
    job_uuid: Uuid,
    target_index: String,
    publication_mode: MigrationPublicationMode,
    #[cfg(test)] test_hooks: super::bulk_build::BulkBuildTestHooks,
) -> Result<(), MigrateError> {
    let spool = import::spool_for_manager(manager)?;
    #[cfg(not(test))]
    let build = BulkBuildService::new(manager, &spool, job_uuid, &target_index);
    #[cfg(test)]
    let post_activation = test_hooks.post_activation.clone();
    #[cfg(test)]
    let build = BulkBuildService::new(manager, &spool, job_uuid, &target_index, test_hooks);
    let publication = build.prepare_publication()?;
    let ((), publication) = import::abort_publication_on_error(
        &spool,
        job_uuid,
        spool
            .transition_migration_phase(job_uuid, MigrationPhase::Staging)
            .map(|_| ())
            .map_err(spool_error),
        publication,
    )?;
    let staging_result =
        import::stage_accepted_bulk_replace(&build, &spool, &publication, job_uuid, &target_index)
            .await;
    let ((), publication) = import::abort_publication_on_error(
        &spool,
        job_uuid,
        staging_result.map(|_| ()),
        publication,
    )?;
    let ((), publication) = import::abort_publication_on_error(
        &spool,
        job_uuid,
        spool
            .transition_migration_phase(job_uuid, MigrationPhase::Activating)
            .map(|_| ())
            .map_err(spool_error),
        publication,
    )?;
    let ((), publication) = import::abort_publication_on_error(
        &spool,
        job_uuid,
        build.cancellation().check(),
        publication,
    )?;
    build.activate(publication, publication_mode).await?;
    #[cfg(test)]
    if let Some(gate) = post_activation {
        gate.entered.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.release.notified())
            .await
            .expect("post-activation checkpoint stalled");
    }
    import::refresh_target(manager, &target_index, publication_mode)?;
    let counts = build.activated_counts()?;
    spool
        .record_import_outcome(
            job_uuid,
            MigrationImportOutcome {
                settings_applied: counts.settings,
                objects_imported: counts.documents,
                synonyms_imported: counts.synonyms,
                rules_imported: counts.rules,
                warnings: Vec::new(),
            },
        )
        .map_err(spool_error)?;
    spool
        .succeed_migration(job_uuid, None)
        .map_err(spool_error)?;
    let _ = spool.delete_export_artifacts_if_present(job_uuid);
    Ok(())
}

fn internal_error() -> MigrateError {
    json_error_parts(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::TestStateBuilder;
    use axum::{
        body::Bytes,
        http::{header, Request},
        routing::post,
        Router,
    };
    use std::{
        convert::Infallible,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll},
        time::Duration,
    };
    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio_stream::Stream;
    use tower::ServiceExt;

    async fn overlay_request(
        app: &Router,
        method: &str,
        path: &str,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/x-ndjson")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn overlay_router(state: Arc<AppState>) -> Router {
        let permit = state.global_mutation_fence.try_admit_mutation().unwrap();
        Router::new()
            .route("/1/migrations/bulk-replace", post(submit_bulk_replace_http))
            .route(
                "/1/migrations/bulk-replace/:job_id",
                axum::routing::get(get_bulk_replace_status_http),
            )
            .layer(Extension(AuthenticatedAppId("overlay-bulk-owner".into())))
            .layer(Extension(permit))
            .with_state(state)
    }

    async fn wait_bulk_outcome(app: &Router, path: &str) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, job) = overlay_request(app, "GET", path, "").await;
                assert_eq!(status, StatusCode::OK, "{job}");
                if job["disposition"] != "running" {
                    break job;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn assert_peer_ack(app: &Router, payload: serde_json::Value, seq: u64) {
        let (status, ack) = crate::handlers::replacement_overlay_facts_tests::call(
            app,
            "POST",
            "/internal/replicate",
            payload,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ack}");
        assert_eq!(ack["acked_seq"], seq);
    }

    async fn assert_replacement_round(
        state: &Arc<AppState>,
        writes: &Router,
        app: &Router,
        payload: &serde_json::Value,
        tail_clear: bool,
        round: usize,
    ) {
        use crate::handlers::replacement_overlay_facts_tests::{call, wait_task};
        use serde_json::json;
        let target = payload["tenant_id"].as_str().unwrap();
        let (entered, observed) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let released = std::sync::Mutex::new(released);
        if tail_clear {
            state
                .migration_runner
                .set_bulk_replace_prepublication_hook_for_test(move || {
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(20))
                        .unwrap();
                });
        }
        let marker = format!("copied-{round}");
        let body = format!("{}\n", json!({"objectID":"same","marker":marker}));
        let (status, receipt) = overlay_request(
            app,
            "POST",
            &format!("/1/migrations/bulk-replace?indexName={target}"),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        if tail_clear {
            tokio::task::spawn_blocking(move || {
                observed.recv_timeout(Duration::from_secs(10)).unwrap()
            })
            .await
            .unwrap();
            let (status, clear) = call(
                writes,
                "POST",
                &format!("/1/indexes/{target}/clear"),
                json!({}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{clear}");
            wait_task(writes, &clear).await;
            release.send(()).unwrap();
        }
        let path = format!(
            "/1/migrations/bulk-replace/{}",
            receipt["jobID"].as_str().unwrap()
        );
        let result = wait_bulk_outcome(app, &path).await;
        state.migration_runner.drain_active_imports().await;
        assert_eq!(result["disposition"], "succeeded", "{result}");
        let expected = if tail_clear {
            None
        } else {
            Some(json!({"_id":"same","marker":marker}))
        };
        let before = state
            .manager
            .get_document(target, "same")
            .unwrap()
            .map(|doc| doc.to_json());
        assert_eq!(before, expected);
        assert_peer_ack(writes, payload.clone(), 1).await;
        let after = state
            .manager
            .get_document(target, "same")
            .unwrap()
            .map(|doc| doc.to_json());
        assert_eq!(after, expected, "delayed pre-cut peer write must not replace the copied body or resurrect a cleared record, round={round}");
    }

    async fn assert_replacement_delayed_peer_retry(tail_clear: bool) {
        use flapjack::{index::write_queue::ReplicatedWriteOrigin, Document, IndexManager};
        use serde_json::json;
        let root = TempDir::new().unwrap();
        let peer_root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        let peer = IndexManager::new_with_node_id(peer_root.path(), "node-b");
        let target = "peer-replacement";
        let clock = chrono::Utc::now().timestamp_millis() as u64 + 60_000;
        peer.create_tenant(target).unwrap();
        peer.add_documents_sync_for_replication_with_origins(
            target,
            vec![(
                Document::from_json(&json!({"objectID":"same","marker":"pre-cut"})).unwrap(),
                ReplicatedWriteOrigin::new(clock, "node-b".into()).with_origin_seq(1),
            )],
        )
        .await
        .unwrap();
        let delayed = peer
            .get_oplog(target)
            .unwrap()
            .read_committed_since(0)
            .unwrap()
            .ops;
        assert_eq!(delayed.len(), 1);
        let writes = crate::test_helpers::build_test_router_for_state(
            state.clone(),
            &root,
            None,
            root.path(),
        );
        let payload = json!({"tenant_id":target,"ops":delayed});
        assert_peer_ack(&writes, payload.clone(), 1).await;
        let app = overlay_router(state.clone());
        for round in 0..2 {
            assert_replacement_round(&state, &writes, &app, &payload, tail_clear, round).await;
        }
        // A genuinely later write still lands; this is not a blanket peer refusal.
        peer.add_documents_sync_for_replication_with_origins(
            target,
            vec![(
                Document::from_json(&json!({"objectID":"same","marker":"later"})).unwrap(),
                ReplicatedWriteOrigin::new(clock + 1, "node-b".into()).with_origin_seq(2),
            )],
        )
        .await
        .unwrap();
        let later = peer
            .get_oplog(target)
            .unwrap()
            .read_committed_since(1)
            .unwrap()
            .ops;
        assert_peer_ack(&writes, json!({"tenant_id":target,"ops":later}), 2).await;
        state.manager.graceful_shutdown().await;
        peer.graceful_shutdown().await;
        drop(writes);
        drop(app);
        drop(state);
        let restarted = IndexManager::new(root.path());
        assert_eq!(
            restarted
                .get_document(target, "same")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "later"
        );
        assert_eq!(
            restarted.search(target, "", None, None, 10).unwrap().total,
            1
        );
        restarted.graceful_shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_peer_retry_cannot_restore_the_pre_cut_body() {
        assert_replacement_delayed_peer_retry(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_peer_retry_cannot_restore_a_tail_cleared_record() {
        assert_replacement_delayed_peer_retry(true).await;
    }

    async fn replace_with_window_write_at(
        state: &Arc<AppState>,
        writes: &Router,
        target: &str,
        final_suffix: bool,
    ) {
        use crate::handlers::replacement_overlay_facts_tests::{call, wait_task};
        use serde_json::json;
        let (entered, observed) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let released = std::sync::Mutex::new(released);
        let checkpoint = Arc::new(move || {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        });
        let _hook = if final_suffix {
            let target = target.to_owned();
            let first = std::sync::atomic::AtomicBool::new(true);
            Some(state.manager.set_configuration_load_hook_for_test(Arc::new(
                move |name, phase| {
                    if name == target
                        && phase == "overlay-prefix-prepared"
                        && first.swap(false, std::sync::atomic::Ordering::SeqCst)
                    {
                        checkpoint();
                    }
                },
            )))
        } else {
            state
                .migration_runner
                .set_bulk_replace_prepublication_hook_for_test(move || checkpoint());
            None
        };
        let app = overlay_router(state.clone());
        let (status, receipt) = overlay_request(
            &app,
            "POST",
            &format!("/1/migrations/bulk-replace?indexName={target}"),
            "{\"objectID\":\"same\",\"marker\":\"copied\"}\n",
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        tokio::task::spawn_blocking(move || {
            observed.recv_timeout(Duration::from_secs(10)).unwrap()
        })
        .await
        .unwrap();
        let (status, task) = call(
            writes,
            "PUT",
            &format!("/1/indexes/{target}/same"),
            json!({"marker":"native-window"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{task}");
        wait_task(writes, &task).await;
        release.send(()).unwrap();
        let result = wait_bulk_outcome(
            &app,
            &format!(
                "/1/migrations/bulk-replace/{}",
                receipt["jobID"].as_str().unwrap()
            ),
        )
        .await;
        state.migration_runner.drain_active_imports().await;
        assert_eq!(result["disposition"], "succeeded", "{result}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_window_floor_rejects_a_real_between_stamp_peer_retry() {
        assert_window_floor_transport(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_receipt_floor_final_suffix_keeps_the_native_proof() {
        assert_window_floor_transport(false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_receipt_floor_snapshot_receiver_keeps_the_replaced_window_proof() {
        assert_window_floor_transport(true, false).await;
    }

    async fn assert_window_floor_transport(snapshot: bool, final_suffix: bool) {
        use flapjack::{
            index::{version_store::VersionProofComparison, write_queue::ReplicatedWriteOrigin},
            Document, IndexManager,
        };
        use serde_json::json;
        let root = TempDir::new().unwrap();
        let peer_root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        let peer = IndexManager::new_with_node_id(peer_root.path(), "node-b");
        let target = "window-floor-peer";
        peer.create_tenant(target).unwrap();
        let writes = crate::test_helpers::build_test_router_for_state(
            state.clone(),
            &root,
            None,
            root.path(),
        );
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let mut frames = Vec::new();
        for (seq, time, marker) in [(1, now + 120_000, "between"), (2, now + 240_000, "high")] {
            peer.add_documents_sync_for_replication_with_origins(
                target,
                vec![(
                    Document::from_json(&json!({"objectID":"same","marker":marker})).unwrap(),
                    ReplicatedWriteOrigin::new(time, "node-b".into()).with_origin_seq(seq),
                )],
            )
            .await
            .unwrap();
            let ops = peer
                .get_oplog(target)
                .unwrap()
                .read_committed_since(seq - 1)
                .unwrap()
                .ops;
            assert_eq!(ops.len(), 1);
            let version = peer.get_object_version(target, "same").unwrap().unwrap();
            let payload = json!({"tenant_id":target,"ops":ops});
            assert_peer_ack(&writes, payload.clone(), seq).await;
            frames.push((payload, version));
        }
        replace_with_window_write_at(&state, &writes, target, final_suffix).await;
        let snapshot_root = TempDir::new().unwrap();
        let snapshot_state = snapshot_proof_state(&snapshot_root, "snapshot-node");
        let snapshot_app = crate::test_helpers::build_test_router_for_state(
            snapshot_state.clone(),
            &snapshot_root,
            None,
            snapshot_root.path(),
        );
        let (proof_state, proof_app) = if snapshot {
            // Export only after the real replacement and its native window task
            // have completed. Assert against the ORIGINAL high proof, so equally
            // wrong source and receiver floors cannot make this test pass.
            receive_proof_snapshot(writes.clone(), snapshot_app.clone(), target).await;
            (&snapshot_state, &snapshot_app)
        } else {
            (&state, &writes)
        };
        let promoted = proof_state
            .manager
            .get_object_version(target, "same")
            .unwrap()
            .unwrap();
        // Refuse the replay experiment unless its metadata already protects the
        // acknowledged body; a regressing implementation fails at this guard.
        assert!(
            promoted.timestamp_ms >= frames[1].1.timestamp_ms,
            "native floor fell: {promoted:?}"
        );
        assert_eq!(
            frames[0].1.compare_replication_proof(&promoted),
            VersionProofComparison::Older
        );
        assert_peer_ack(proof_app, frames[0].0.clone(), 1).await;
        assert_eq!(
            proof_state
                .manager
                .get_document(target, "same")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "native-window"
        );
        assert_eq!(
            proof_state
                .manager
                .get_object_version(target, "same")
                .unwrap()
                .unwrap(),
            promoted
        );
        snapshot_state.manager.graceful_shutdown().await;
        state.manager.graceful_shutdown().await;
        peer.graceful_shutdown().await;
        drop(writes);
        drop(state);
        drop(snapshot_app);
        drop(snapshot_state);
        let restarted = IndexManager::new(if snapshot {
            snapshot_root.path()
        } else {
            root.path()
        });
        assert_eq!(
            restarted
                .get_document(target, "same")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "native-window"
        );
        assert_eq!(
            restarted
                .get_object_version(target, "same")
                .unwrap()
                .unwrap(),
            promoted
        );
        assert_eq!(
            restarted.search(target, "", None, None, 10).unwrap().total,
            1
        );
        restarted.graceful_shutdown().await;
    }

    struct SnapshotProofNode {
        url: String,
        close: Option<tokio::sync::oneshot::Sender<()>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl SnapshotProofNode {
        async fn start(app: Router) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (close, closed) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(async {
                    let _ = closed.await;
                })
                .await
                .unwrap();
            });
            Self {
                url,
                close: Some(close),
                server,
            }
        }

        async fn stop(mut self) {
            self.close.take().unwrap().send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), &mut self.server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    impl Drop for SnapshotProofNode {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn snapshot_proof_state(root: &TempDir, node: &str) -> Arc<AppState> {
        let mut state = TestStateBuilder::new(root).with_analytics().build();
        state.manager = flapjack::IndexManager::new_with_node_id(root.path(), node);
        Arc::new(state)
    }

    async fn receive_proof_snapshot(source: Router, receiver: Router, target: &str) {
        let source = SnapshotProofNode::start(source).await;
        let receiver = SnapshotProofNode::start(receiver).await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let exported = client
            .get(format!("{}/internal/snapshot/{target}", source.url))
            .send()
            .await
            .unwrap();
        assert_eq!(exported.status(), StatusCode::OK);
        let bytes = exported.bytes().await.unwrap();
        assert!(!bytes.is_empty());
        let imported = client
            .post(format!("{}/1/indexes/{target}/import", receiver.url))
            .header("content-type", "application/gzip")
            .body(bytes)
            .send()
            .await
            .unwrap();
        let status = imported.status();
        let body: serde_json::Value = imported.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "imported");
        source.stop().await;
        receiver.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_clear_peer_and_snapshot_preserve_the_existing_proof() {
        use crate::handlers::replacement_overlay_facts_tests::{call, wait_task};
        use serde_json::json;
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        let c = TempDir::new().unwrap();
        let source = snapshot_proof_state(&a, "source-node");
        let receiver = snapshot_proof_state(&b, "replayed-node");
        let source_app =
            crate::test_helpers::build_test_router_for_state(source.clone(), &a, None, a.path());
        let receiver_app =
            crate::test_helpers::build_test_router_for_state(receiver.clone(), &b, None, b.path());
        let target = "peer-clear-proof";
        source.manager.create_tenant(target).unwrap();
        source
            .manager
            .add_documents_durable(
                target,
                vec![
                    flapjack::Document::from_json(&json!({"objectID":"same","marker":"old"}))
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        let initial = source
            .manager
            .get_oplog(target)
            .unwrap()
            .read_committed_since(0)
            .unwrap()
            .ops;
        let (status, ack) = call(
            &receiver_app,
            "POST",
            "/internal/replicate",
            json!({"tenant_id":target,"ops":initial}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ack}");
        // A retry before the clear and one after it must not change its per-id evidence.
        let (status, retry) = call(
            &receiver_app,
            "POST",
            "/internal/replicate",
            json!({"tenant_id":target,"ops":initial}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{retry}");
        let (status, clear) = call(
            &source_app,
            "POST",
            &format!("/1/indexes/{target}/clear"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{clear}");
        wait_task(&source_app, &clear).await;
        let tail = source
            .manager
            .get_oplog(target)
            .unwrap()
            .read_committed_since(initial.last().unwrap().seq)
            .unwrap()
            .ops;
        assert!(tail.iter().any(|op| op.op_type == "clear_index"));
        let (status, ack) = call(
            &receiver_app,
            "POST",
            "/internal/replicate",
            json!({"tenant_id":target,"ops":tail}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ack}");
        let (status, retry) = call(
            &receiver_app,
            "POST",
            "/internal/replicate",
            json!({"tenant_id":target,"ops":initial}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{retry}");
        assert!(source
            .manager
            .get_document(target, "same")
            .unwrap()
            .is_none());
        assert!(receiver
            .manager
            .get_document(target, "same")
            .unwrap()
            .is_none());
        let fresh = snapshot_proof_state(&c, "snapshot-node");
        let fresh_app =
            crate::test_helpers::build_test_router_for_state(fresh.clone(), &c, None, c.path());
        // Two full nodes exchange the actual snapshot over TCP. The receiver
        // enters through middleware, import_snapshot and the production install
        // owner, rather than invoking the archive decoder directly.
        receive_proof_snapshot(source_app.clone(), fresh_app.clone(), target).await;
        let proof = source
            .manager
            .get_object_version(target, "same")
            .unwrap()
            .unwrap();
        let replayed = receiver
            .manager
            .get_object_version(target, "same")
            .unwrap()
            .unwrap();
        let restored = fresh
            .manager
            .get_object_version(target, "same")
            .unwrap()
            .unwrap();
        // Local oplog coordinates differ; source stamp, origin and erased effect do not.
        for candidate in [replayed, restored] {
            assert_eq!(
                (
                    candidate.timestamp_ms,
                    candidate.node_id,
                    candidate.origin_seq,
                    candidate.effect_digest,
                    candidate.tombstone
                ),
                (
                    proof.timestamp_ms,
                    proof.node_id.clone(),
                    proof.origin_seq,
                    proof.effect_digest,
                    proof.tombstone
                )
            );
        }
        let (status, retry) = call(
            &fresh_app,
            "POST",
            "/internal/replicate",
            json!({"tenant_id":target,"ops":initial}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{retry}");
        assert!(fresh
            .manager
            .get_document(target, "same")
            .unwrap()
            .is_none());
        let after_retry = fresh
            .manager
            .get_object_version(target, "same")
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                after_retry.timestamp_ms,
                after_retry.node_id,
                after_retry.origin_seq,
                after_retry.effect_digest,
                after_retry.tombstone
            ),
            (
                proof.timestamp_ms,
                proof.node_id,
                proof.origin_seq,
                proof.effect_digest,
                proof.tombstone
            )
        );
        source.manager.graceful_shutdown().await;
        receiver.manager.graceful_shutdown().await;
        fresh.manager.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn replacement_overlay_bulk_capture_preserves_typed_refusal() {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).build_shared();
        state.manager.create_tenant("bulk-capture").unwrap();
        state
            .manager
            .add_documents_durable(
                "bulk-capture",
                vec![
                    flapjack::Document::from_json(&serde_json::json!({"objectID":"old"})).unwrap(),
                ],
            )
            .await
            .unwrap();
        flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
            &state.manager,
            "bulk-capture",
        );
        let app = overlay_router(state.clone());
        let (status, body) = overlay_request(
            &app,
            "POST",
            "/1/migrations/bulk-replace?indexName=bulk-capture",
            "{\"objectID\":\"stage\"}\n",
        )
        .await;
        state.manager.graceful_shutdown().await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "replacement_history_unavailable", "{body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("original cut row"),
            "{body}"
        );
    }

    async fn assert_bulk_overlay_and_failure_surface(trim: bool, initially_absent: bool) {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).build_shared();
        if !initially_absent {
            state.manager.create_tenant("bulk-overlay").unwrap();
            state
                .manager
                .add_documents_durable(
                    "bulk-overlay",
                    vec![flapjack::Document::from_json(
                        &serde_json::json!({"objectID":"same","marker":"old"}),
                    )
                    .unwrap()],
                )
                .await
                .unwrap();
        }
        let (entered, observed) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let released = std::sync::Mutex::new(released);
        state
            .migration_runner
            .set_bulk_replace_prepublication_hook_for_test(move || {
                entered.send(()).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
            });
        let app = overlay_router(state.clone());
        let (status, receipt) = overlay_request(
            &app,
            "POST",
            "/1/migrations/bulk-replace?indexName=bulk-overlay",
            concat!(
                "{\"objectID\":\"same\",\"marker\":\"staged\"}\n",
                "{\"objectID\":\"deleted\",\"marker\":\"staged\"}\n"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        tokio::task::spawn_blocking(move || {
            observed.recv_timeout(Duration::from_secs(10)).unwrap()
        })
        .await
        .unwrap();
        if initially_absent {
            state.manager.create_tenant("bulk-overlay").unwrap();
        }
        state
            .manager
            .add_documents_durable(
                "bulk-overlay",
                vec![flapjack::Document::from_json(
                    &serde_json::json!({"objectID":"same","marker":"acknowledged"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        state
            .manager
            .delete_documents_durable("bulk-overlay", vec!["deleted".into()])
            .await
            .unwrap();
        if trim {
            flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
                &state.manager,
                "bulk-overlay",
            );
        }
        release.send(()).unwrap();
        let path = format!(
            "/1/migrations/bulk-replace/{}",
            receipt["jobID"].as_str().unwrap()
        );
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = overlay_request(&app, "GET", &path, "").await;
                assert_eq!(status, StatusCode::OK, "{body}");
                if body["disposition"] != "running" {
                    break body;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        state.migration_runner.drain_active_imports().await;
        let body = state
            .manager
            .get_document("bulk-overlay", "same")
            .unwrap()
            .unwrap()
            .to_json();
        let deleted = state
            .manager
            .get_document("bulk-overlay", "deleted")
            .unwrap();
        let spool = import::spool_for_manager(&state.manager).unwrap();
        let job = Uuid::parse_str(receipt["jobID"].as_str().unwrap()).unwrap();
        let metadata = spool.read_async_migration_metadata(job).unwrap();
        let transaction = metadata.publication_transaction_id.as_ref().unwrap();
        let stage_left = flapjack::index::manager::publication::PublicationPaths::new(
            root.path(),
            &flapjack::index::manager::publication::PublicationTarget::new("bulk-overlay").unwrap(),
            transaction,
        )
        .staging
        .exists();
        state.manager.graceful_shutdown().await;
        assert_eq!(body["marker"], "acknowledged");
        assert!(deleted.is_none());
        assert!(!stage_left, "bulk replacement left private staging");
        if trim || initially_absent {
            assert_eq!(result["disposition"], "failed", "{result}");
            assert_eq!(
                result["errors"][0]["code"],
                if initially_absent {
                    "replacement_destination_created"
                } else {
                    "replacement_history_unavailable"
                },
                "{result}"
            );
            assert!(
                result["errors"][0]["message"]
                    .as_str()
                    .unwrap()
                    .contains(if initially_absent {
                        "Start a new replacement now that it exists"
                    } else {
                        "retry when writes are quieter"
                    }),
                "{result}"
            );
        } else {
            assert_eq!(result["disposition"], "succeeded", "{result}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_bulk_real_http_overlays_documents() {
        assert_bulk_overlay_and_failure_surface(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_bulk_real_http_retains_failure_reason() {
        assert_bulk_overlay_and_failure_surface(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_bulk_absent_target_created_during_upload_fails_with_reason() {
        assert_bulk_overlay_and_failure_surface(false, true).await;
    }

    struct FirstPollPendingStream {
        polls: Arc<AtomicUsize>,
        first_poll: Arc<Notify>,
    }

    impl Stream for FirstPollPendingStream {
        type Item = Result<Bytes, Infallible>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            this.polls.fetch_add(1, Ordering::SeqCst);
            this.first_poll.notify_one();
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn oversized_declared_content_length_is_rejected_before_body_poll() {
        const MAX_BYTES: u64 = 32;

        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp)
            .with_bulk_replace_max_bytes(MAX_BYTES)
            .build_shared();
        let mutation_permit = state.global_mutation_fence.try_admit_mutation().unwrap();
        let app = Router::new()
            .route("/1/migrations/bulk-replace", post(submit_bulk_replace_http))
            .with_state(state);
        let polls = Arc::new(AtomicUsize::new(0));
        let first_poll = Arc::new(Notify::new());
        let body = Body::from_stream(FirstPollPendingStream {
            polls: Arc::clone(&polls),
            first_poll: Arc::clone(&first_poll),
        });
        let mut request = Request::builder()
            .method("POST")
            .uri("/1/migrations/bulk-replace?indexName=declared_over_cap")
            .header(header::CONTENT_LENGTH, MAX_BYTES + 1)
            .body(body)
            .unwrap();
        request
            .extensions_mut()
            .insert(AuthenticatedAppId("bulk-owner-app".to_string()));
        request.extensions_mut().insert(mutation_permit);

        let mut response = Box::pin(app.oneshot(request));
        tokio::select! {
            biased;
            response = &mut response => {
                let response = response.unwrap();
                assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
                assert_eq!(
                    polls.load(Ordering::SeqCst),
                    0,
                    "an oversized declared upload must be refused before polling its body",
                );
            }
            _ = first_poll.notified() => {
                assert_eq!(
                    polls.load(Ordering::SeqCst),
                    0,
                    "an oversized declared upload must be refused before polling its body",
                );
            }
        }
    }
    // Park the first writer admitted after replacement while the bulk job
    // refreshes and counts. Both acknowledgements must survive a cold reopen.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_new_writer_during_refresh_survives_reopen() {
        use crate::handlers::replacement_overlay_facts_tests::{call, wait_task};
        use flapjack::index::manager::replacement_overlay_test_support::before_http_commit;
        use std::sync::atomic::AtomicBool;
        const TARGET: &str = "overlay-after-activation";
        const LIMIT: Duration = Duration::from_secs(10);
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        state.manager.create_tenant(TARGET).unwrap();
        let writes = crate::test_helpers::build_test_router_for_state(
            state.clone(),
            &root,
            None,
            root.path(),
        );
        let app = overlay_router(state.clone());
        let gate = state.migration_runner.pause_after_activation_for_test();
        let activation = gate.clone();
        // Dropping the driver disconnects the bounded commit gate on panic.
        let driver = tokio::spawn(async move {
            let (status, receipt) = overlay_request(
                &app,
                "POST",
                &format!("/1/migrations/bulk-replace?indexName={TARGET}"),
                "{\"objectID\":\"replacement\",\"marker\":\"staged\"}\n",
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let path = format!(
                "/1/migrations/bulk-replace/{}",
                receipt["jobID"].as_str().unwrap()
            );
            tokio::time::timeout(LIMIT, activation.entered.notified())
                .await
                .unwrap();
            let entered = Arc::new(Notify::new());
            let signal = entered.clone();
            let (release, released) = std::sync::mpsc::channel();
            let released = std::sync::Mutex::new(released);
            let first = AtomicBool::new(true);
            let held = Arc::new(AtomicBool::new(false));
            let holding = held.clone();
            let hook = before_http_commit(
                TARGET,
                Arc::new(move |_| {
                    if first.swap(false, Ordering::SeqCst) {
                        holding.store(true, Ordering::SeqCst);
                        signal.notify_one();
                        let _ = released.lock().unwrap().recv_timeout(LIMIT);
                        holding.store(false, Ordering::SeqCst);
                    }
                }),
            );
            let write_path = format!("/1/indexes/{TARGET}/after");
            let (outcome, (status, reply)) = tokio::join!(
                async {
                    tokio::time::timeout(LIMIT, entered.notified())
                        .await
                        .unwrap();
                    activation.release.notify_one();
                    let terminal = wait_bulk_outcome(&app, &path).await;
                    let still_held = held.load(Ordering::SeqCst);
                    release.send(()).unwrap();
                    assert!(still_held, "writer escaped before terminal receipt");
                    terminal
                },
                call(
                    &writes,
                    "PUT",
                    &write_path,
                    serde_json::json!({"marker":"after"})
                )
            );
            drop(hook);
            assert_eq!(status, StatusCode::OK);
            wait_task(&writes, &reply).await;
            outcome
        });
        let result = driver.await;
        gate.release.notify_one();
        state.migration_runner.drain_active_imports().await;
        state.manager.graceful_shutdown().await;
        drop(state);
        let outcome = result.unwrap();
        let fresh = flapjack::IndexManager::new(root.path());
        let marker = |id: &str| {
            fresh
                .get_document(TARGET, id)
                .ok()
                .flatten()
                .map(|d| d.to_json()["marker"].clone())
        };
        let staged = marker("replacement");
        let after = marker("after");
        fresh.graceful_shutdown().await;
        assert_eq!(staged, Some(serde_json::json!("staged")));
        assert_eq!(after, Some(serde_json::json!("after")));
        assert_eq!(outcome["disposition"], "succeeded");
        // The new writer was still held before commit at count time.
        assert_eq!(outcome["objectsImported"]["imported"], 1);
    }

    async fn assert_http_model_ndjson(busy: bool, in_process: bool) {
        let target = if busy {
            "http-bulk-busy"
        } else {
            "http-bulk-overlay"
        };
        use crate::handlers::replacement_overlay_facts_tests::ContinuousOverlayModel;
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        state.manager.create_tenant(target).unwrap();
        let writes = crate::test_helpers::build_test_router_for_state(
            state.clone(),
            &root,
            None,
            root.path(),
        );
        let model = ContinuousOverlayModel::start(
            writes,
            target,
            &[
                "http-model-0",
                "http-model-1",
                "http-model-2",
                "http-model-3",
            ],
        )
        .await;
        let model = if busy { model.refuse_at_cap() } else { model };
        let hook = model.observe_phases(&state.manager).await;
        let app = overlay_router(state.clone());
        let (status,receipt)=overlay_request(&app,"POST",&format!("/1/migrations/bulk-replace?indexName={target}"),
            "{\"objectID\":\"http-model-0\",\"marker\":\"bulk-stage\"}\n{\"objectID\":\"bulk-only\"}\n").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        let path = format!(
            "/1/migrations/bulk-replace/{}",
            receipt["jobID"].as_str().unwrap()
        );
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, body) = overlay_request(&app, "GET", &path, "").await;
                assert_eq!(status, StatusCode::OK, "{body}");
                if body["disposition"] != "running" {
                    assert_eq!(
                        body["disposition"],
                        if busy { "failed" } else { "succeeded" },
                        "{body}"
                    );
                    if busy {
                        assert_eq!(
                            body["errors"][0]["code"], "replacement_catch_up_busy",
                            "{body}"
                        );
                        assert!(
                            body["errors"][0]["message"]
                                .as_str()
                                .unwrap()
                                .contains("Retry"),
                            "{body}"
                        );
                    }
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        state.migration_runner.drain_active_imports().await;
        drop(hook);
        if in_process {
            model
                .finish_with_follow_up(
                    &state.manager,
                    if busy {
                        vec![]
                    } else {
                        vec![
                            serde_json::json!({"objectID":"http-model-0","marker":"bulk-stage"}),
                            serde_json::json!({"objectID":"bulk-only"}),
                        ]
                    },
                    &root,
                    || async {
                        if !busy {
                            return None;
                        }

                        let (status, receipt) = overlay_request(
                            &app,
                            "POST",
                            &format!("/1/migrations/bulk-replace?indexName={target}"),
                            "{\"objectID\":\"retry\"}
",
                        )
                        .await;
                        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
                        let path = format!(
                            "/1/migrations/bulk-replace/{}",
                            receipt["jobID"].as_str().unwrap()
                        );
                        tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                let (_, body) = overlay_request(&app, "GET", &path, "").await;
                                if body["disposition"] != "running" {
                                    assert_eq!(body["disposition"], "succeeded", "{body}");
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        state.migration_runner.drain_active_imports().await;
                        assert_eq!(state.manager.tenant_durable_doc_count(target).unwrap(), 1);
                        assert!(state
                            .manager
                            .get_document(target, "retry")
                            .unwrap()
                            .is_some());

                        Some(vec![serde_json::json!({"objectID":"retry"})])
                    },
                )
                .await;
        } else {
            model
                .finish(
                    &state.manager,
                    if busy {
                        vec![]
                    } else {
                        vec![
                            serde_json::json!({"objectID":"http-model-0","marker":"bulk-stage"}),
                            serde_json::json!({"objectID":"bulk-only"}),
                        ]
                    },
                    &root,
                )
                .await;
        }
        if busy && !in_process {
            let fresh = TestStateBuilder::new(&root).build_shared();
            let app = overlay_router(fresh.clone());
            let (status, receipt) = overlay_request(
                &app,
                "POST",
                &format!("/1/migrations/bulk-replace?indexName={target}"),
                "{\"objectID\":\"retry\"}\n",
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
            let path = format!(
                "/1/migrations/bulk-replace/{}",
                receipt["jobID"].as_str().unwrap()
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let (_, body) = overlay_request(&app, "GET", &path, "").await;
                    if body["disposition"] != "running" {
                        assert_eq!(body["disposition"], "succeeded", "{body}");
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            fresh.migration_runner.drain_active_imports().await;
            assert_eq!(fresh.manager.tenant_durable_doc_count(target).unwrap(), 1);
            assert!(fresh
                .manager
                .get_document(target, "retry")
                .unwrap()
                .is_some());
            fresh.manager.graceful_shutdown().await;
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_ndjson_busy_retry_in_same_process() {
        assert_http_model_ndjson(true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_http_model_ndjson_crosses_every_admission_phase() {
        assert_http_model_ndjson(false, false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_ndjson_busy_status_then_fresh_upload_succeeds() {
        assert_http_model_ndjson(true, false).await;
    }
}
