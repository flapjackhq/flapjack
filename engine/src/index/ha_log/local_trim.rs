//! A verified immutable snapshot bounds local retention; it never deletes S3 data.
use super::*;
use std::io::Read;

impl SnapshotNote {
    pub fn validate_identity(&self, tenant: &str, identity: &str) -> Result<()> {
        let prefix = format!("snapshots/{identity}/");
        let name = self.snapshot_key.strip_prefix(&prefix).unwrap_or("");
        if self.format != 1
            || self.tenant_id != tenant
            || self.index_identity != identity
            || self.floor > self.cursor.slot
            || (self.promotion_number > 0 && (self.writer_id.is_empty() || self.cursor.slot == 0))
            || !name.starts_with(&format!("{:020}-", self.cursor.slot))
            || !name.ends_with(".tar.gz")
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            || self.snapshot_sha256.len() != 64
            || !self.snapshot_sha256.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(invalid("invalid published snapshot note"));
        }
        Ok(())
    }
}

impl HaLog {
    pub async fn snapshot_published(
        &self,
        manager: &Arc<IndexManager>,
        note: SnapshotNote,
    ) -> Result<()> {
        let context = self
            .index_context(&note.tenant_id)
            .ok_or_else(|| invalid("snapshot index is not configured"))?;
        self.snapshot_published_context(manager, &context, note)
            .await
    }

    pub async fn snapshot_published_context(
        &self,
        manager: &Arc<IndexManager>,
        context: &HaIndexContext,
        note: SnapshotNote,
    ) -> Result<()> {
        let registration = context.registration();
        note.validate_identity(&registration.tenant_id, &registration.identity)?;
        // The immutable upload belongs to the captured old namespace. It must
        // never select a replacement registration to update its local cache.
        if context.check_current(self).is_err() {
            return Ok(());
        }
        let pin = context.pin(manager, self)?;
        remember(&context.upload, note);
        trim(manager, &registration.tenant_id, &context.upload, pin).await
    }

    pub async fn refresh_snapshot_note(
        &self,
        manager: &Arc<IndexManager>,
        tenant: &str,
    ) -> Result<()> {
        let context = self
            .index_context(tenant)
            .ok_or_else(|| invalid("index is not configured"))?;
        self.refresh_snapshot_context(manager, &context).await
    }

    pub(super) async fn trim_context(
        &self,
        manager: &Arc<IndexManager>,
        context: &HaIndexContext,
    ) -> Result<()> {
        if context.upload.verified_snapshot.lock().unwrap().is_none() {
            return Ok(());
        }
        let pin = context.pin(manager, self)?;
        trim(
            manager,
            &context.registration().tenant_id,
            &context.upload,
            pin,
        )
        .await
    }

    pub(super) async fn refresh_snapshot_context(
        &self,
        manager: &Arc<IndexManager>,
        context: &HaIndexContext,
    ) -> Result<()> {
        let pin = context.pin(manager, self)?;
        let upload = &context.upload;
        let registration = context.registration();
        let tenant = &registration.tenant_id;
        let identity = &registration.identity;
        let config = context.config();
        let keys = config.snapshot_notes(identity).await?;
        let Some(key) = keys.last() else {
            return Ok(());
        };
        let already_verified = upload
            .verified_snapshot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(seen, _)| seen == key);
        if already_verified {
            return trim(manager, tenant, upload, pin).await;
        }
        let bytes = config
            .get(key)
            .await?
            .ok_or_else(|| invalid("listed snapshot note disappeared"))?;
        let note: SnapshotNote = serde_json::from_slice(&bytes)?;
        note.validate_identity(tenant, identity)?;
        if *key != format!("{}.json", note.snapshot_key) {
            return Err(invalid("snapshot note key mismatch"));
        }
        let archive = tempfile::Builder::new()
            .prefix(".tmp-ha-verify-")
            .tempfile_in(&manager.base_path)?;
        config
            .download_file(&note.snapshot_key, archive.path())
            .await?;
        let checked = note.clone();
        let blocking_pin = pin.clone();
        tokio::task::spawn_blocking(move || {
            let _pin = blocking_pin;
            verify_archive(archive.path(), &checked)
        })
        .await
        .map_err(|e| invalid(e.to_string()))??;
        context.check_current(self)?;
        remember(upload, note);
        trim(manager, tenant, upload, pin).await
    }
}

fn remember(upload: &IndexUpload, note: SnapshotNote) {
    let mut verified = upload.verified_snapshot.lock().unwrap();
    if verified
        .as_ref()
        .is_none_or(|(_, old)| old.cursor.slot <= note.cursor.slot)
    {
        *verified = Some((format!("{}.json", note.snapshot_key), note));
    }
}

pub(super) async fn trim(
    manager: &Arc<IndexManager>,
    tenant: &str,
    upload: &IndexUpload,
    pin: HaIndexWorkGuard,
) -> Result<()> {
    let snapshot = upload
        .verified_snapshot
        .lock()
        .unwrap()
        .as_ref()
        .map(|(_, note)| note.cursor.source_seq)
        .unwrap_or(0);
    if snapshot == 0 {
        return Ok(());
    }
    // Replay publishes its attempted journal in memory before saving it.
    // Only confirmed advances after a successful durable journal save (or a
    // checked startup journal), for both roles. Preserve every row above that
    // durable cursor even while a newer snapshot is already verified.
    let uploaded = upload.confirmed.load(Ordering::Acquire);
    let manager = Arc::clone(manager);
    let index = tenant.to_owned();
    // A concurrent checkpoint can hold the copy pin for a large tree. Waiting
    // for it must not occupy the async uploader/observer runtime threads.
    let (removed, through) = tokio::task::spawn_blocking(move || {
        let _pin = pin;
        let Some(oplog) = manager.get_existing_oplog(&index)? else {
            return Ok((0, 0));
        };
        let committed = oplog.committed_seq()?.unwrap_or(0).min(oplog.current_seq());
        let through = committed.min(uploaded).min(snapshot);
        if through == 0 || through <= oplog.ha_trim_limit() {
            return Ok((0, through));
        }
        let path = manager.base_path.join(&index);
        #[cfg(all(test, feature = "s3-snapshots"))]
        super::snapshot_capture::retry_projection_capture_tests::checkpoint(
            &path,
            super::snapshot_capture::retry_projection_capture_tests::Point::TrimAttempt,
        );
        // Retain the same owner through physical retirement, not only export.
        let projection_owner =
            crate::index::snapshot::HaSnapshotStage::retry_owner_blocking(&oplog, &path)?;
        if let Some(owner) = projection_owner.as_ref() {
            crate::index::snapshot::HaSnapshotStage::checkpoint_retry_owned(
                owner, &oplog, &path, through,
            )?;
        }
        #[cfg(all(test, feature = "s3-snapshots"))]
        super::snapshot_capture::retry_projection_capture_tests::checkpoint(
            &path,
            super::snapshot_capture::retry_projection_capture_tests::Point::AfterProjection,
        );
        let removed = oplog.truncate_before(through.saturating_add(1))?;
        oplog.set_ha_trim_limit(through);
        Ok::<_, FlapjackError>((removed, through))
    })
    .await
    .map_err(|error| invalid(error.to_string()))??;
    if removed > 0 {
        tracing::info!(
            tenant,
            through,
            removed,
            "HA local oplog sealed segments trimmed"
        );
    }
    Ok(())
}

pub(super) async fn observe(
    manager: Weak<IndexManager>,
    log: Weak<HaLog>,
    context: HaIndexContext,
) {
    let tenant = context.registration().tenant_id;
    loop {
        if context.stopped() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(end_check::MAINTENANCE_INTERVAL) => {},
            _ = context.upload.stop_wake.notified() => {},
        }
        let (Some(manager), Some(log)) = (manager.upgrade(), log.upgrade()) else {
            return;
        };
        if context.stopped() {
            return;
        }
        if let Err(error) = log.refresh_snapshot_context(&manager, &context).await {
            tracing::warn!(tenant, %error, "HA snapshot observation did not advance the trim bound");
        }
    }
}

fn verify_archive(path: &Path, note: &SnapshotNote) -> Result<()> {
    if sha256_file(path)? != note.snapshot_sha256 {
        return Err(invalid("snapshot digest mismatch"));
    }
    let reader = flate2::read::GzDecoder::new(std::io::BufReader::new(std::fs::File::open(path)?));
    let mut archive = tar::Archive::new(reader);
    let mut embedded = None;
    let mut committed = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let normalized: PathBuf = path
            .components()
            .filter(|p| *p != std::path::Component::CurDir)
            .collect();
        if normalized == Path::new(SNAPSHOT_FILE) || normalized == Path::new("committed_seq") {
            if entry.size() > 1024 * 1024 {
                return Err(invalid("snapshot checkpoint metadata is oversized"));
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            if normalized == Path::new(SNAPSHOT_FILE) {
                if embedded.is_some() {
                    return Err(invalid("duplicate snapshot manifest"));
                }
                embedded = Some(serde_json::from_slice::<SnapshotNote>(&bytes)?);
            } else {
                if committed.is_some() {
                    return Err(invalid("duplicate snapshot committed sequence"));
                }
                let value = std::str::from_utf8(&bytes)
                    .map_err(|_| invalid("snapshot committed sequence is not UTF-8"))?
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| invalid("snapshot committed sequence is invalid"))?;
                committed = Some(value);
            }
        }
    }
    let embedded = embedded.ok_or_else(|| invalid("snapshot has no embedded checkpoint"))?;
    if embedded.format != note.format
        || embedded.tenant_id != note.tenant_id
        || embedded.index_identity != note.index_identity
        || embedded.cursor != note.cursor
        || embedded.floor != note.floor
        || embedded.leadership() != note.leadership()
        || committed.unwrap_or(0) < note.cursor.source_seq
    {
        return Err(invalid("snapshot state and note position disagree"));
    }
    Ok(())
}
