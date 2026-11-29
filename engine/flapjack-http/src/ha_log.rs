//! Startup restore and snapshot boundaries for the opt-in document S3 log.
use flapjack::error::{FlapjackError, Result};
use flapjack::index::ha_log::{
    log_key, save_recovered_cursor, sha256_file, Cursor, HaLogConfig, LogObject, SnapshotNote,
    SNAPSHOT_FILE,
};
use flapjack::IndexManager;
use std::sync::Arc;

/// Replacing/clearing an index would reuse sequence coordinates beneath an
/// active uploader. Those write types are deliberately unavailable in slice 1.
/// Reuse the existing route policy so POST searches remain readable.
pub(crate) async fn scope_guard(
    axum::extract::State(state): axum::extract::State<Arc<crate::handlers::AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::Method;
    if state.manager.ha_log().is_none()
        || matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        )
        || crate::auth::route_policy(request.method(), request.uri().path()).effect
            == crate::auth::RouteEffect::Read
    {
        return next.run(request).await;
    }
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str())
        .unwrap_or("");
    let allowed = matches!(
        (request.method().as_str(), route),
        (
            "POST",
            "/1/indexes/:indexName"
                | "/1/indexes/:indexName/batch"
                | "/1/indexes/:indexName/snapshot"
        ) | ("PUT" | "DELETE", "/1/indexes/:indexName/:objectID")
    );
    if allowed {
        if route != "/1/indexes/:indexName/snapshot" {
            let log = state.manager.ha_log().unwrap();
            return match log.document_request(next.run(request)).await {
                Ok(response) => response,
                Err(_) => {
                    let mut response = crate::error_response::json_error(
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "HA write confirmation deadline expired",
                    );
                    response.headers_mut().insert(
                        "x-flapjack-write-ambiguous",
                        axum::http::HeaderValue::from_static("true"),
                    );
                    response
                        .headers_mut()
                        .insert("retry-after", axum::http::HeaderValue::from_static("1"));
                    response
                }
            };
        }
        return next.run(request).await;
    }
    crate::error_response::json_error(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "HA slice 1 permits document save, batch, delete and snapshot only",
    )
}

fn invalid(message: impl Into<String>) -> FlapjackError {
    FlapjackError::S3(format!("HA restore: {}", message.into()))
}

/// Check write eligibility before a handler creates or loads a tenant. Generic
/// manager reopening remains usable for reads and maintenance outside this map.
pub(crate) fn admit_document_index(manager: &IndexManager, tenant: &str) -> Result<()> {
    if let Some(log) = manager.ha_log() {
        log.admit(tenant)?;
    }
    Ok(())
}

/// HA combined document admissions do not run standard-replica forwarding.
/// Settings mutations are already refused by scope_guard. Also reject persisted
/// configurations before serving, including those recovered from a snapshot.
pub(crate) fn reject_replica_configuration(manager: &IndexManager) -> Result<()> {
    for entry in std::fs::read_dir(&manager.base_path)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if flapjack::validate_index_name(name).is_err() {
            continue;
        }
        let path = entry.path().join("settings.json");
        if !path.exists() {
            continue;
        }
        let settings = flapjack::index::settings::IndexSettings::load(path)?;
        if settings.primary.is_some() || settings.replicas.as_ref().is_some_and(|r| !r.is_empty()) {
            return Err(FlapjackError::InvalidDocument(format!(
                "HA slice 1 does not support replica configuration on index {name}"
            )));
        }
    }
    Ok(())
}

/// Publish only completely restored trees. A crash during replay leaves the
/// live index absent, so restart repeats recovery rather than uploading a
/// partly replayed local oplog as if it were new primary writes.
pub(crate) async fn restore_empty_indexes(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
) -> Result<()> {
    for (tenant, identity) in &config.identities {
        if manager.base_path.join(tenant).exists() {
            continue;
        }
        let restore_started = std::time::Instant::now();
        let staging = tempfile::Builder::new()
            .prefix(".tmp-ha-restore-")
            .tempdir_in(&manager.base_path)?;
        let staged = IndexManager::new(staging.path());
        let mut cursor = Cursor::default();
        let download_started = std::time::Instant::now();
        let snapshot_download_ms;
        let snapshot_install_ms;
        let mut snapshot_bytes = 0;
        if let Some(key) = config.snapshot_notes(identity).await?.last() {
            let bytes = config
                .get(key)
                .await?
                .ok_or_else(|| invalid("listed snapshot note disappeared"))?;
            let note: SnapshotNote = serde_json::from_slice(&bytes)?;
            if note.format != 1
                || note.tenant_id != *tenant
                || note.index_identity != *identity
                || note.floor != 0
                || !note
                    .snapshot_key
                    .starts_with(&format!("snapshots/{identity}/"))
                || !note.snapshot_key.ends_with(".tar.gz")
            {
                return Err(invalid("invalid snapshot note identity or floor"));
            }
            let archive = tempfile::Builder::new()
                .prefix(".tmp-ha-download-")
                .tempfile_in(&manager.base_path)?;
            snapshot_bytes = config
                .download_file(&note.snapshot_key, archive.path())
                .await? as usize;
            snapshot_download_ms = download_started.elapsed().as_secs_f64() * 1000.0;
            let install_started = std::time::Instant::now();
            let expected = note.snapshot_sha256.clone();
            let destination = staging.path().join(tenant);
            tokio::task::spawn_blocking(move || {
                if sha256_file(archive.path())? != expected {
                    return Err(invalid("snapshot digest mismatch"));
                }
                flapjack::index::snapshot::import_ha_from_file(archive.path(), &destination)
            })
            .await
            .map_err(|e| invalid(e.to_string()))??;
            let embedded: SnapshotNote = serde_json::from_slice(&std::fs::read(
                staging.path().join(tenant).join(SNAPSHOT_FILE),
            )?)?;
            if embedded.format != 1
                || embedded.tenant_id != *tenant
                || embedded.index_identity != *identity
                || embedded.cursor != note.cursor
                || embedded.floor != note.floor
                || flapjack::index::oplog::read_committed_seq(&staging.path().join(tenant))
                    != note.cursor.source_seq
            {
                return Err(invalid("snapshot state and log position disagree"));
            }
            cursor = note.cursor;
            snapshot_install_ms = install_started.elapsed().as_secs_f64() * 1000.0;
        } else {
            snapshot_download_ms = download_started.elapsed().as_secs_f64() * 1000.0;
            let install_started = std::time::Instant::now();
            staged.create_tenant(tenant)?;
            snapshot_install_ms = install_started.elapsed().as_secs_f64() * 1000.0;
        }
        let replay_started = std::time::Instant::now();
        let mut replayed_objects = 0;
        let mut replayed_entries = 0;
        loop {
            let next = cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?;
            let Some(bytes) = config.get(&log_key(identity, next)).await? else {
                break;
            };
            let (object, next_cursor) =
                LogObject::decode_stored_after(&bytes, tenant, identity, &cursor)?;
            staged.replay_ha_entries(tenant, &object.entries).await?;
            let seq = staged
                .get_existing_oplog(tenant)?
                .ok_or_else(|| invalid("replay produced no oplog"))?
                .committed_seq()?
                .unwrap_or(0);
            if seq != next_cursor.source_seq {
                return Err(invalid("replay changed source sequence coordinates"));
            }
            cursor = next_cursor;
            replayed_objects += 1;
            replayed_entries += object.entries.len();
        }
        let log_replay_ms = replay_started.elapsed().as_secs_f64() * 1000.0;
        let publish_started = std::time::Instant::now();
        staged.drain_all_write_queues().await?;
        save_recovered_cursor(
            &staging.path().join(tenant),
            identity,
            &config.prefix,
            cursor.clone(),
        )?;
        // Release all Tantivy and sqlite handles before the directory is moved.
        staged.unload(&tenant.to_string())?;
        drop(staged);
        let synced_tree = staging.path().join(tenant);
        tokio::task::spawn_blocking(move || flapjack::index::snapshot::sync_ha_tree(&synced_tree))
            .await
            .map_err(|e| invalid(e.to_string()))??;
        std::fs::rename(staging.path().join(tenant), manager.base_path.join(tenant))?;
        std::fs::File::open(&manager.base_path)?.sync_all()?;
        tracing::info!(
            tenant,
            slot = cursor.slot,
            seq = cursor.source_seq,
            restore_elapsed_ms = restore_started.elapsed().as_secs_f64() * 1000.0,
            snapshot_download_ms,
            snapshot_install_ms,
            log_replay_ms,
            publish_ms = publish_started.elapsed().as_secs_f64() * 1000.0,
            snapshot_bytes,
            replayed_objects,
            replayed_entries,
            "HA snapshot plus log restore complete"
        );
    }
    Ok(())
}

/// A single quiesce guard covers drain, exact log confirmation, manifest write
/// and byte export. Upload happens after the immutable bytes are complete.
pub(crate) async fn snapshot_to_s3(
    manager: &Arc<IndexManager>,
    tenant: &str,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let quiesce_started = std::time::Instant::now();
    let guard = manager.quiesce_tenant(&tenant.to_string()).await?;
    let export_started = std::time::Instant::now();
    let mut note = log.checkpoint(manager, tenant).await?;
    let path = manager.base_path.join(tenant);
    let archive =
        tokio::task::spawn_blocking(move || flapjack::index::snapshot::export_ha_to_file(&path))
            .await
            .map_err(|e| invalid(e.to_string()))??;
    drop(guard);
    let write_quiesce_ms = quiesce_started.elapsed().as_secs_f64() * 1000.0;
    let snapshot_export_ms = export_started.elapsed().as_secs_f64() * 1000.0;
    let timestamp = chrono::Utc::now()
        .timestamp_nanos_opt()
        .ok_or_else(|| invalid("snapshot clock out of range"))?;
    let key = format!(
        "snapshots/{}/{:020}-{timestamp}-{}.tar.gz",
        note.index_identity,
        note.cursor.slot,
        uuid::Uuid::new_v4()
    );
    note.snapshot_key = key.clone();
    let size = archive.as_file().metadata()?.len();
    let (archive, digest) = tokio::task::spawn_blocking(move || {
        let digest = sha256_file(archive.path())?;
        Ok::<_, FlapjackError>((archive, digest))
    })
    .await
    .map_err(|e| invalid(e.to_string()))??;
    note.snapshot_sha256 = digest;
    let upload_started = std::time::Instant::now();
    log.config.create_file(&key, archive.path()).await?;
    let snapshot_upload_ms = upload_started.elapsed().as_secs_f64() * 1000.0;
    log.config
        .create(&format!("{key}.json"), &serde_json::to_vec(&note)?)
        .await?;
    // Slice 1 never invokes retention or deletes log/snapshot objects.
    Ok(
        serde_json::json!({"status": "uploaded", "key": key, "size_bytes": size, "log_number": note.cursor.slot, "source_seq": note.cursor.source_seq, "floor": 0, "write_quiesce_ms": write_quiesce_ms, "snapshot_export_ms": snapshot_export_ms, "snapshot_upload_ms": snapshot_upload_ms}),
    )
}
