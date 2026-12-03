//! Startup restore and snapshot boundaries for the opt-in document S3 log.
use flapjack::error::{FlapjackError, Result};
use flapjack::index::ha_log::{
    save_recovered_position, sha256_file, Cursor, HaIndexContext, HaIndexWorkGuard, HaLog,
    HaLogConfig, Leadership, NextLogObject, SnapshotNote, SNAPSHOT_FILE,
};
use flapjack::IndexManager;
use std::sync::Arc;

/// Supported mutations enter the ordered HA log. Permanently unsupported
/// shapes receive the fixed refusal; POST searches retain the read policy.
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
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let route = route.as_str();
    let allowed = matches!(
        (request.method().as_str(), route),
        (
            "POST",
            "/1/indexes/:indexName"
                | "/1/indexes/:indexName/batch"
                | "/1/indexes/:indexName/snapshot"
                | "/internal/ha/promote"
                | "/internal/ha/indexes"
                | "/internal/ha/replace"
        ) | ("PUT" | "DELETE", "/1/indexes/:indexName/:objectID")
            | ("POST" | "PUT", "/1/indexes/:indexName/:objectID/partial")
            | (
                "POST",
                "/1/indexes/:indexName/clear" | "/1/indexes/:indexName/deleteByQuery"
            )
            | ("DELETE", "/internal/ha/indexes")
            | ("PUT", "/internal/application-configuration")
            | ("POST" | "PUT", "/1/indexes/:indexName/settings")
            | (
                "PUT" | "DELETE",
                "/1/indexes/:indexName/rules/:objectID"
                    | "/1/indexes/:indexName/synonyms/:objectID"
            )
            | (
                "POST",
                "/1/indexes/:indexName/rules/batch"
                    | "/1/indexes/:indexName/rules/clear"
                    | "/1/indexes/:indexName/synonyms/batch"
                    | "/1/indexes/:indexName/synonyms/clear"
                    | "/1/indexes/:indexName/rules/search"
                    | "/1/indexes/:indexName/synonyms/search"
            )
    );
    if allowed {
        let request = if route == "/1/indexes/:indexName/settings" {
            match settings_payload_guard(request).await {
                Ok(request) => request,
                Err(response) => return response,
            }
        } else {
            request
        };
        if !matches!(
            route,
            "/1/indexes/:indexName/snapshot"
                | "/internal/ha/promote"
                | "/internal/ha/indexes"
                | "/internal/application-configuration"
                | "/1/indexes/:indexName/settings"
                | "/1/indexes/:indexName/rules/search"
                | "/1/indexes/:indexName/synonyms/search"
        ) {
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
    axum::response::IntoResponse::into_response(fixed_refusal())
}

fn invalid(message: impl Into<String>) -> FlapjackError {
    FlapjackError::S3(format!("HA restore: {}", message.into()))
}

/// Check write eligibility before a handler creates or loads a tenant. Generic
/// manager reopening remains usable for reads and maintenance outside this map.
pub(crate) fn admit_document_index(manager: &IndexManager, tenant: &str) -> Result<()> {
    if let Some(log) = manager.ha_log() {
        if manager.ha_replica_primary(tenant)?.is_some() {
            return Err(FlapjackError::InvalidQuery(
                "HA replicas are read-only; write to the primary index".into(),
            ));
        }
        log.admit(tenant).map_err(|_| {
            FlapjackError::Forbidden(
                "HA writes are not configured or are stopped for this index".into(),
            )
        })?;
        // A previous failed worker may have left durable admission for startup
        // replay. Its synchronous writer acquisition can fail before a task is
        // allocated, so apply the same HA retry contract at this boundary.
        manager.get_or_load(tenant).map_err(|error| match error {
            FlapjackError::Tantivy(ref message)
                if message.contains("Failed to acquire Lockfile: LockBusy") =>
            {
                FlapjackError::IndexPaused(tenant.to_owned())
            }
            other => other,
        })?;
    }
    Ok(())
}

/// Derived standard views are rebuilt from their primary's complete logged settings.
/// An unfinished ordinary settings operation cannot cross into HA startup.
pub(crate) fn reject_replica_configuration(manager: &IndexManager) -> Result<()> {
    for record in manager.settings_task_records()? {
        if matches!(
            record.task.status,
            flapjack::TaskStatus::Enqueued | flapjack::TaskStatus::Processing
        ) {
            return Err(FlapjackError::InvalidDocument(format!(
                "HA cannot reopen unfinished ordinary settings on index {}",
                record.tenant
            )));
        }
    }
    let files = ha_settings_files(manager)?;
    // Prune stale sidecars before validating children, independent of directory order.
    for (name, settings) in &files {
        if settings.primary.is_none() {
            manager.reconcile_ha_replica_views(name)?;
        }
    }
    for (name, settings) in files {
        if settings.primary.is_some() && manager.base_path.join(&name).exists() {
            manager.ha_replica_primary(&name)?.ok_or_else(|| {
                FlapjackError::InvalidDocument(format!(
                    "HA replica has no canonical primary: {name}"
                ))
            })?;
        }
    }
    Ok(())
}

fn ha_settings_files(
    manager: &IndexManager,
) -> Result<Vec<(String, flapjack::index::settings::IndexSettings)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&manager.base_path)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if flapjack::validate_index_name(&name).is_err() {
            continue;
        }
        let file = entry.path().join("settings.json");
        if file.is_file() {
            files.push((name, flapjack::index::settings::IndexSettings::load(file)?));
        }
    }
    Ok(files)
}

/// Publish only completely restored trees. A crash during replay leaves the
/// live index absent, so restart repeats recovery rather than uploading a
/// partly replayed local oplog as if it were new primary writes.
pub(crate) async fn restore_empty_indexes(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
) -> Result<()> {
    for (tenant, identity) in &config.identities {
        let index_config = config.startup_index_config(tenant)?;
        flapjack::index::ha_log::quarantine_marked_indexes(&manager.base_path, &index_config)?;
        restore_one_index(manager, &index_config, tenant, identity, None).await?;
    }
    Ok(())
}

pub(crate) async fn restore_registered_index(
    manager: &Arc<IndexManager>,
    log: &HaLog,
    context: &HaIndexContext,
    pin: HaIndexWorkGuard,
) -> Result<()> {
    context.check_current(log)?;
    let registration = context.registration();
    restore_one_index(
        manager,
        context.config(),
        &registration.tenant_id,
        &registration.identity,
        Some((log, context, pin)),
    )
    .await?;
    manager.reconcile_ha_replica_views(&registration.tenant_id)
}

async fn restore_one_index(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    generation: Option<(&HaLog, &HaIndexContext, HaIndexWorkGuard)>,
) -> Result<()> {
    for attempt in 0..3 {
        match restore_one_attempt(manager, config, tenant, identity, generation.clone()).await {
            Err(FlapjackError::S3(error))
                if attempt < 2
                    && (error.contains("snapshot file GET HTTP 404")
                        || error.contains("listed snapshot note disappeared")
                        || error.contains("file GET body:")) =>
            {
                tracing::warn!(
                    tenant,
                    attempt,
                    "snapshot disappeared during restore; selecting newest note again"
                );
            }
            result => return result,
        }
    }
    unreachable!()
}

async fn restore_one_attempt(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    generation: Option<(&HaLog, &HaIndexContext, HaIndexWorkGuard)>,
) -> Result<()> {
    if manager.base_path.join(tenant).exists() {
        return Ok(());
    }
    let restore_started = std::time::Instant::now();
    let staging = tempfile::Builder::new()
        .prefix(".tmp-ha-restore-")
        .tempdir_in(&manager.base_path)?;
    let staging = Arc::new(staging);
    let staged = IndexManager::new(staging.path());
    let mut cursor = Cursor::default();
    let mut leadership = Leadership::default();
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
            || note.tenant_id != tenant
            || note.index_identity != identity
            || note.floor > note.cursor.slot
            || (note.promotion_number > 0 && note.writer_id.is_empty())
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
        let (downloaded_bytes, digest) = config
            .download_file_hashed(&note.snapshot_key, archive.path())
            .await?;
        snapshot_bytes = downloaded_bytes as usize;
        if digest != note.snapshot_sha256 {
            return Err(invalid("snapshot digest mismatch"));
        }
        snapshot_download_ms = download_started.elapsed().as_secs_f64() * 1000.0;
        let install_started = std::time::Instant::now();
        let destination = staging.path().join(tenant);
        let owner = Arc::clone(&staging);
        let pin = generation.as_ref().map(|(_, _, pin)| pin.clone());
        tokio::task::spawn_blocking(move || {
            let _owner = owner;
            let _pin = pin;
            flapjack::index::snapshot::import_ha_from_file(archive.path(), &destination)
        })
        .await
        .map_err(|e| invalid(e.to_string()))??;
        let embedded: SnapshotNote = serde_json::from_slice(&std::fs::read(
            staging.path().join(tenant).join(SNAPSHOT_FILE),
        )?)?;
        if embedded.format != 1
            || embedded.tenant_id != tenant
            || embedded.index_identity != identity
            || embedded.cursor != note.cursor
            || embedded.floor != note.floor
            || embedded.leadership() != note.leadership()
            || flapjack::index::oplog::read_committed_seq(&staging.path().join(tenant))
                != note.cursor.source_seq
        {
            return Err(invalid("snapshot state and log position disagree"));
        }
        leadership = note.leadership();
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
        if let Some((log, context, _)) = &generation {
            context.check_current(log)?;
        }
        let bytes = match read_restore_position(config, tenant, identity, &cursor).await? {
            NextLogObject::Object(bytes) => bytes,
            NextLogObject::End => break,
            _ => {
                return Err(invalid(
                    "restore must restart from a newer verified image or repair a log hole",
                ))
            }
        };
        let group =
            read_restore_group(config, tenant, identity, &cursor, &leadership, &bytes).await?;
        let complete = if group.reached_missing_slot {
            match read_restore_position(config, tenant, identity, &group.cursor).await? {
                NextLogObject::End => true,
                NextLogObject::Object(_) => false,
                _ => return Err(invalid("restore reached a hole or a newer snapshot floor")),
            }
        } else {
            false
        };
        staged.replay_ha_entries(tenant, &group.entries).await?;
        let seq = staged
            .get_existing_oplog(tenant)?
            .map(|oplog| oplog.committed_seq())
            .transpose()?
            .flatten()
            .unwrap_or(0);
        if seq != group.cursor.source_seq {
            return Err(invalid("replay changed source sequence coordinates"));
        }
        replayed_objects += group.objects;
        replayed_entries += group.entries.len();
        cursor = group.cursor;
        leadership = group.leadership;
        // New arrivals during this final commit are tailed after publication.
        // Waiting for another post-commit End can starve a fresh busy follower.
        if complete {
            break;
        }
    }
    let log_replay_ms = replay_started.elapsed().as_secs_f64() * 1000.0;
    let publish_started = std::time::Instant::now();
    staged.drain_all_write_queues().await?;
    save_recovered_position(
        &staging.path().join(tenant),
        identity,
        &config.prefix,
        cursor.clone(),
        leadership,
    )?;
    let task_floor = staged.ha_task_number_floor();
    flapjack::index::ha_log::save_recovered_task_floor(&staging.path().join(tenant), task_floor)?;
    manager.raise_ha_task_floor(task_floor)?;
    // Release all Tantivy and sqlite handles before the directory is moved.
    staged.unload(&tenant.to_string())?;
    drop(staged);
    let synced_tree = staging.path().join(tenant);
    let owner = Arc::clone(&staging);
    let pin = generation.as_ref().map(|(_, _, pin)| pin.clone());
    tokio::task::spawn_blocking(move || {
        let _owner = owner;
        let _pin = pin;
        flapjack::index::snapshot::sync_ha_tree(&synced_tree)
    })
    .await
    .map_err(|e| invalid(e.to_string()))??;
    if let Some((log, context, _)) = &generation {
        context.check_current(log)?;
    }
    std::fs::rename(staging.path().join(tenant), manager.base_path.join(tenant))?;
    std::fs::File::open(&manager.base_path)?.sync_all()?;
    flapjack::index::ha_log::finish_rebuild(&manager.base_path, tenant)?;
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
    Ok(())
}

async fn read_restore_group(
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    cursor: &Cursor,
    leadership: &Leadership,
    first: &[u8],
) -> Result<flapjack::index::ha_log::ReplayGroup> {
    let mut retries_left = 2;
    loop {
        match config
            .read_replay_group(tenant, identity, cursor, leadership, first)
            .await
        {
            Err(FlapjackError::S3(_)) if retries_left > 0 => {
                retries_left -= 1;
                tracing::warn!(
                    tenant,
                    retries_left,
                    "retrying HA restore group at unchanged cursor"
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            result => return result,
        }
    }
}

async fn read_restore_position(
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    cursor: &Cursor,
) -> Result<NextLogObject> {
    // Reads alone are safe to repeat. Keep the applied cursor fixed rather than
    // throwing away committed replay. Exhaustion still fails startup without
    // publishing the staged index; no failed read establishes absence.
    let mut retries_left = 2;
    loop {
        match config.next_log_object(tenant, identity, cursor).await {
            Err(FlapjackError::S3(_)) if retries_left > 0 => {
                retries_left -= 1;
                tracing::warn!(
                    tenant,
                    retries_left,
                    "retrying HA restore read at unchanged cursor"
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            result => return result,
        }
    }
}

/// Quiesce through drain, exact log confirmation, checkpoint write and staging.
/// Compress and upload from immutable input after write admission is reopened.
pub(crate) async fn snapshot_to_s3(
    manager: &Arc<IndexManager>,
    tenant: &str,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let context = log.index_context(tenant).ok_or_else(|| {
        FlapjackError::Forbidden("HA snapshots are not configured for this index".into())
    })?;
    snapshot_context_to_s3(manager, &context).await
}

/// Keep the admitted generation and namespace through export and upload. A
/// scheduled export must never re-resolve its name into a replacement index.
pub(crate) async fn snapshot_context_to_s3(
    manager: &Arc<IndexManager>,
    context: &HaIndexContext,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let lifetime = log.snapshot_lifetime(context).await?;
    let manager = Arc::clone(manager);
    let context = context.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _lifetime = lifetime;
        let result = snapshot_owned_to_s3(&manager, &context).await;
        let _ = send.send(result);
    });
    receive.await.map_err(|error| invalid(error.to_string()))?
}

async fn snapshot_owned_to_s3(
    manager: &Arc<IndexManager>,
    context: &HaIndexContext,
) -> Result<serde_json::Value> {
    let log = manager
        .ha_log()
        .ok_or_else(|| invalid("HA log is disabled"))?;
    let registration = context.registration();
    let tenant = registration.tenant_id.as_str();
    let config = context.config();
    let quiesce_started = std::time::Instant::now();
    let (mut note, guard) = log.snapshot_boundary_context(manager, context).await?;
    let export_started = std::time::Instant::now();
    let path = manager.base_path.join(tenant);
    let (archive, write_quiesce_ms) = tokio::task::spawn_blocking(move || {
        let staged = flapjack::index::snapshot::stage_ha_snapshot(&path)?;
        // The immutable stage owns every file compression will read. Release
        // refusal here, in this same blocking owner, before any gzip work.
        drop(guard);
        let write_quiesce_ms = quiesce_started.elapsed().as_secs_f64() * 1000.0;
        #[cfg(any(test, feature = "fault-injection"))]
        flapjack::index::snapshot::ha_snapshot_checkpoint_for_test("STAGE")?;
        let archive = staged.archive()?;
        Ok::<_, FlapjackError>((archive, write_quiesce_ms))
    })
    .await
    .map_err(|e| invalid(e.to_string()))??;
    let snapshot_export_ms = export_started.elapsed().as_secs_f64() * 1000.0;
    tracing::info!(
        tenant,
        write_quiesce_ms,
        snapshot_export_ms,
        "HA snapshot write admission reopened"
    );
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
    context.check_not_retired()?;
    let barrier = flapjack::index::ha_log::begin_snapshot_upload(manager, context, &key)?;
    config.create_file(&key, archive.path()).await?;
    flapjack::index::ha_log::finish_snapshot_upload(manager, &barrier)?;
    #[cfg(any(test, feature = "fault-injection"))]
    tokio::task::spawn_blocking(|| {
        flapjack::index::snapshot::ha_snapshot_checkpoint_for_test("UPLOAD")
    })
    .await
    .map_err(|error| invalid(error.to_string()))??;

    let snapshot_upload_ms = upload_started.elapsed().as_secs_f64() * 1000.0;
    context.check_not_retired()?;
    let barrier =
        flapjack::index::ha_log::begin_snapshot_upload(manager, context, &format!("{key}.json"))?;
    config
        .create(&format!("{key}.json"), &serde_json::to_vec(&note)?)
        .await?;
    flapjack::index::ha_log::finish_snapshot_upload(manager, &barrier)?;
    let published_key = format!("{key}.json");
    let published = config
        .get(&published_key)
        .await?
        .ok_or_else(|| invalid("published snapshot note read-back missing"))?;
    if published != serde_json::to_vec(&note)? {
        return Err(invalid("published snapshot note read-back differs"));
    }
    log.snapshot_published_context(manager, context, note.clone())
        .await?;
    config
        .retain_two_snapshots(tenant, &registration.identity)
        .await?;
    Ok(
        serde_json::json!({"status": "uploaded", "key": key, "size_bytes": size, "upload_mode": config.snapshot_upload_mode(size), "log_number": note.cursor.slot, "source_seq": note.cursor.source_seq, "floor": 0, "write_quiesce_ms": write_quiesce_ms, "snapshot_export_ms": snapshot_export_ms, "snapshot_upload_ms": snapshot_upload_ms}),
    )
}

/// Admit before any index effect; the canonical worker retains the operation if
/// its HTTP waiter expires. Rules and synonyms wait for their exact row in S3.
pub(crate) async fn metadata_write(
    state: &Arc<crate::handlers::AppState>,
    tenant: &str,
    operation: &str,
    payload: serde_json::Value,
) -> std::result::Result<axum::Json<serde_json::Value>, crate::error_response::HandlerError> {
    admit_document_index(&state.manager, tenant)?;
    let task = state
        .manager
        .enqueue_ha_metadata(tenant, operation, payload)?;
    state.manager.wait_for_write_durable(&task.id).await?;
    Ok(axum::Json(
        serde_json::json!({"taskID":task.numeric_id,"updatedAt":chrono::Utc::now().to_rfc3339()}),
    ))
}

pub(crate) fn fixed_refusal() -> crate::error_response::HandlerError {
    (
        axum::http::StatusCode::CONFLICT,
        "This operation is not available on a high-availability index".to_owned(),
    )
        .into()
}

async fn settings_payload_guard(
    request: axum::extract::Request,
) -> std::result::Result<axum::extract::Request, axum::response::Response> {
    use axum::response::IntoResponse;
    let limit = crate::router::max_body_mb_from_value(
        std::env::var("FLAPJACK_MAX_BODY_MB").ok().as_deref(),
    )
    .saturating_mul(1024 * 1024);
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, limit).await.map_err(|_| {
        crate::error_response::json_error(
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "Request body too large",
        )
    })?;
    if serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|value| {
            value.as_object().map(|fields| {
                ["primary", "embedders"]
                    .iter()
                    .any(|key| fields.contains_key(*key))
            })
        })
        .unwrap_or(false)
    {
        return Err(fixed_refusal().into_response());
    }
    Ok(axum::extract::Request::from_parts(
        parts,
        axum::body::Body::from(bytes),
    ))
}
