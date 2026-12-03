//! Bounded groups preserve every canonical row and whole-object checkpoints.
use super::*;

pub struct ReplayGroup {
    pub cursor: Cursor,
    pub leadership: Leadership,
    pub entries: Vec<OpLogEntry>,
    pub objects: usize,
    pub encoded_bytes: usize,
    pub reached_missing_slot: bool,
}

impl ReplayGroup {
    pub fn new(cursor: Cursor, leadership: Leadership) -> Self {
        Self {
            cursor,
            leadership,
            entries: Vec::new(),
            objects: 0,
            encoded_bytes: 0,
            reached_missing_slot: false,
        }
    }

    pub fn push(&mut self, tenant: &str, identity: &str, bytes: &[u8]) -> Result<()> {
        let (object, cursor) =
            LogObject::decode_stored_after(bytes, tenant, identity, &self.cursor)?;
        let leadership = self.leadership.after(&object)?;
        self.entries.extend(object.entries);
        self.cursor = cursor;
        self.leadership = leadership;
        self.objects += 1;
        self.encoded_bytes = self.encoded_bytes.saturating_add(bytes.len());
        Ok(())
    }
}

impl HaLogConfig {
    /// A prefetch miss only ends this group; the caller still owns the full
    /// rule9 End check. The first oversized object always makes progress.
    pub async fn read_replay_group(
        &self,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
        leadership: &Leadership,
        first: &[u8],
    ) -> Result<ReplayGroup> {
        let mut group = ReplayGroup::new(cursor.clone(), leadership.clone());
        group.push(tenant, identity, first)?;
        while group.encoded_bytes < MAX_ENTRIES_BYTES {
            let next = group
                .cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?;
            let Some(bytes) = self.get(&log_key(identity, next)).await? else {
                group.reached_missing_slot = true;
                break;
            };
            if group.encoded_bytes.saturating_add(bytes.len()) > MAX_ENTRIES_BYTES {
                break;
            }
            group.push(tenant, identity, &bytes)?;
        }
        Ok(group)
    }
}

pub(super) async fn apply_group(
    manager: &Arc<IndexManager>,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
    group: ReplayGroup,
) -> Result<()> {
    let committed = {
        let mut pending = upload.replay_pending.lock().await;
        manager.settle_ha_replay_task(tenant, &mut pending).await?;
        let before = committed_position(manager, tenant)?;
        // A crash can leave the database ahead of the saved group cursor.
        // Skip covered whole objects BEFORE requiring exact equality.
        if before < group.cursor.source_seq {
            manager
                .replay_ha_entries_owned(tenant, &group.entries, &mut pending)
                .await?;
            let after = committed_position(manager, tenant)?;
            if after != group.cursor.source_seq {
                return Err(invalid("applier changed source sequence coordinates"));
            }
            after
        } else {
            before
        }
    };
    if committed < group.cursor.source_seq {
        return Err(invalid("replay group was not committed"));
    }
    journal.max_task_number = journal
        .max_task_number
        .max(task_numbers::max_number(&group.entries)?);
    manager.raise_ha_task_floor(journal.max_task_number)?;
    journal.cursor = group.cursor;
    journal.leadership = group.leadership;
    journal.applied_at_ms = chrono::Utc::now().timestamp_millis();
    save_progress(manager, tenant, upload, journal).await?;
    task_numbers::publish_replayed(manager, tenant, upload, &group.entries)?;
    upload.note_object();
    if journal.promotion_intent.is_none() {
        upload
            .confirmed
            .store(journal.cursor.source_seq, Ordering::Release);
    }
    Ok(())
}

pub(super) fn committed_position(manager: &IndexManager, tenant: &str) -> Result<u64> {
    Ok(manager
        .get_existing_oplog(tenant)?
        .map(|log| log.committed_seq())
        .transpose()?
        .flatten()
        .unwrap_or(0))
}

pub(super) fn require_committed_end(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
) -> Result<()> {
    if committed_position(manager, tenant)? != journal.cursor.source_seq {
        rebuild::mark(
            manager,
            tenant,
            upload,
            journal,
            "committed state differs from checked log endpoint",
        )?;
        return Err(invalid(
            "checked End does not cover committed state; rebuild required",
        ));
    }
    Ok(())
}

pub(super) async fn save_progress(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
) -> Result<()> {
    // Retain this exact attempted state even if rename/directory sync fails.
    // Never let a retry reconstruct different claim bytes from an older clone.
    *upload.journal.lock().await = journal.clone();
    if let Err(error) = journal.save(&manager.base_path.join(tenant).join(STATE_FILE)) {
        fencing::hold(upload, "local HA journal persistence failed");
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn slice3_failed_plan_sync_holds_immutable_claim_before_any_network() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let config = super::super::tests::config("http://127.0.0.1:9");
        let upload = IndexUpload::new(
            &config,
            IndexRegistration {
                tenant_id: "docs".into(),
                identity: "unique-docs".into(),
                bucket: "test".into(),
                region: "us-east-1".into(),
                prefix: String::new(),
                snapshots: false,
            },
            uuid::Uuid::new_v4(),
        );
        let mut journal = Journal::fresh("unique-docs", "");
        let mut object = LogObject::new(
            "docs",
            "unique-docs",
            &journal.cursor,
            vec![],
            &journal.own_writer_id,
            1,
        )
        .unwrap();
        object.record_type = "takeover".into();
        let wire = serde_json::to_string(&object).unwrap();
        journal.promotion_intent = Some(1);
        journal.pending = Some(object);
        journal.pending_wire = Some(wire.clone());
        std::fs::create_dir(root.path().join("docs").join(STATE_FILE)).unwrap();
        upload.writable.store(true, Ordering::Release);
        assert!(save_progress(&manager, "docs", &upload, &journal)
            .await
            .is_err());
        assert!(
            upload.held.lock().unwrap().is_some(),
            "failed metadata sync left the worker retrying from an older journal"
        );
        assert!(!upload.writable.load(Ordering::Acquire));
        assert_eq!(
            upload.journal.lock().await.pending_wire.as_ref(),
            Some(&wire)
        );
        manager.graceful_shutdown().await;
    }
}
