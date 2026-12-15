use super::{publication, validate_index_name, IndexManager};
use crate::error::{FlapjackError, Result};
use crate::index::oplog::{AppendDurability, OpLog, OpLogEntry, OpLogFinalizationPermit};
use std::sync::Arc;

pub(super) fn is_immediately_committed_op(op_type: &str) -> bool {
    matches!(
        op_type,
        "settings"
            | "replace_stage_vectors"
            | "replace_commit"
            | "save_synonym"
            | "save_synonyms"
            | "delete_synonym"
            | "clear_synonyms"
            | "save_rule"
            | "save_rules"
            | "delete_rule"
            | "clear_rules"
            | "clear_index"
            | "move_index"
            | "copy_index"
    )
}

/// An appended sequence with exclusive finalization and retained tenant lifecycle ownership.
/// Drop the receipt after readback (and before another append or tenant replacement).
pub struct OpLogAppendReceipt {
    oplog: Arc<OpLog>,
    sequence: u64,
    expected: AppendedOperationIdentity,
    taskless_recovery_sequence: Option<u64>,
    finalization: OpLogFinalizationPermit,
    _admission: Option<publication::PublicationEpochAdmissionGuard>,
}

struct AppendedOperationIdentity {
    tenant_id: String,
    op_type: String,
    payload: serde_json::Value,
}

impl AppendedOperationIdentity {
    fn matches(&self, entry: &OpLogEntry) -> bool {
        entry.tenant_id == self.tenant_id
            && entry.op_type == self.op_type
            && entry.payload == self.payload
    }
}

impl OpLogAppendReceipt {
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn commit_effect(&mut self) -> Result<()> {
        self.finalization
            .advance_committed_seq(self.sequence, std::iter::once(self.sequence))?;
        self.finalization.mark_safe();
        Ok(())
    }
    /// Read exactly the appended row while lifecycle replacement and retraction are excluded.
    ///
    /// An absent or corrupt row disproves the durability this append already certified,
    /// so the failure withdraws that certification and leaves the oplog fail-closed until
    /// the existing recovery owner reconciles the tail with the durable watermark.
    pub fn read_entry(&mut self) -> Result<OpLogEntry> {
        let entry = self
            .oplog
            .read_retained_row(self.sequence)
            .and_then(|entry| {
                entry.ok_or_else(|| {
                    FlapjackError::Io(format!(
                        "appended oplog sequence {} is absent during readback",
                        self.sequence
                    ))
                })
            })
            .and_then(|entry| {
                if self.expected.matches(&entry) {
                    Ok(entry)
                } else {
                    Err(FlapjackError::Io(format!(
                        "oplog sequence {} does not match its append receipt",
                        self.sequence
                    )))
                }
            });
        match entry {
            Ok(entry) => Ok(entry),
            Err(readback_error) => {
                if let Err(recovery_error) = self
                    .finalization
                    .require_recovery(self.taskless_recovery_sequence)
                {
                    return Err(FlapjackError::Io(format!(
                        "{readback_error}; failed to preserve durable readback recovery: {recovery_error}"
                    )));
                }
                Err(readback_error)
            }
        }
    }
}

impl IndexManager {
    pub(super) fn acquire_oplog_result(
        &self,
        tenant_id: &str,
        existing_only: bool,
    ) -> Result<Arc<OpLog>> {
        if let Err(error) = validate_index_name(tenant_id) {
            tracing::warn!("[OPLOG {}] invalid tenant id: {}", tenant_id, error);
            return Err(error);
        }
        let entry = self
            .oplogs
            .entry(tenant_id.to_string())
            .or_try_insert_with(|| {
                let oplog_dir = self.base_path.join(tenant_id).join("oplog");
                let opened = if existing_only {
                    OpLog::open_existing(&oplog_dir, tenant_id, &self.node_id)
                } else {
                    OpLog::open(&oplog_dir, tenant_id, &self.node_id)
                };
                opened.map(Arc::new).map_err(|e| {
                    tracing::error!("[OPLOG {}] open failed: {}", tenant_id, e);
                    e
                })
            });
        let oplog = match entry {
            Ok(e) => Arc::clone(&e),
            Err(error) => return Err(error.clone()),
        };
        #[cfg(feature = "s3-snapshots")]
        if let Some(context) = self.ha_log().and_then(|log| log.index_context(tenant_id)) {
            oplog.enable_ha_append_checks()?;
            oplog.bind_ha_pipeline(context);
        }
        Ok(oplog)
    }

    // Only GuardedIndexCopy calls this, retaining both existing tenant fences
    // through synced append and exact-row readback. Re-entering shared admission
    // here would wait on the exclusive source fence this operation already owns.
    pub(super) async fn append_copy_oplog_while_quiesced(
        &self,
        source: &str,
        payload: serde_json::Value,
    ) -> Result<OpLogEntry> {
        self.append_oplog_while_quiesced(source, "copy_index", payload)
            .await
    }

    /// The caller retains its exclusive lifecycle fence through effect and row.
    /// No fresh admission may be attempted while that same fence is held.
    pub(super) async fn append_oplog_while_quiesced(
        &self,
        source: &str,
        op_type: &str,
        payload: serde_json::Value,
    ) -> Result<OpLogEntry> {
        let oplog = self.get_or_create_oplog_result(source)?;
        let mut permit = oplog.acquire_finalization().await?;
        let expected = AppendedOperationIdentity {
            tenant_id: source.to_owned(),
            op_type: op_type.to_owned(),
            payload: payload.clone(),
        };
        // Library-test observation at the effect itself, not before finish_log.
        #[cfg(test)]
        assert!(
            publication::publication_admission_is_fenced(
                &self.base_path,
                &publication::PublicationTarget::new(source)?
            ),
            "lifecycle fence must still be held at the actual metadata append"
        );
        let sequence = oplog.append(op_type, payload, AppendDurability::Synced)?;
        permit.advance_committed_seq(sequence, std::iter::once(sequence))?;
        permit.mark_safe();
        let mut receipt = OpLogAppendReceipt {
            oplog,
            sequence,
            expected,
            taskless_recovery_sequence: Some(sequence),
            finalization: permit,
            _admission: None,
        };
        receipt.read_entry()
    }

    /// Append with the operation's durability policy and retain ownership for exact-row readback.
    pub async fn append_oplog(
        &self,
        tenant_id: &str,
        op_type: &str,
        payload: serde_json::Value,
    ) -> Result<OpLogAppendReceipt> {
        self.append_oplog_owned(tenant_id, op_type, payload, None, None)
            .await
    }

    /// Append to the same index incarnation a caller already inspected.
    pub async fn append_oplog_at_epoch(
        &self,
        tenant_id: &str,
        op_type: &str,
        payload: serde_json::Value,
        observed: publication::PublicationEpoch,
    ) -> Result<OpLogAppendReceipt> {
        self.append_oplog_owned(tenant_id, op_type, payload, None, Some(observed))
            .await
    }

    #[cfg(feature = "s3-snapshots")]
    pub(crate) async fn append_ha_metadata_row(
        &self,
        tenant_id: &str,
        task: &str,
        op_type: &str,
        payload: serde_json::Value,
        replay: Option<&OpLogEntry>,
    ) -> Result<OpLogAppendReceipt> {
        self.append_oplog_owned(tenant_id, op_type, payload, Some((task, replay)), None)
            .await
    }

    async fn append_oplog_owned(
        &self,
        tenant_id: &str,
        op_type: &str,
        mut payload: serde_json::Value,
        ha_task: Option<(&str, Option<&OpLogEntry>)>,
        observed: Option<publication::PublicationEpoch>,
    ) -> Result<OpLogAppendReceipt> {
        let deferred = ha_task.is_some();
        let (task, replay) = ha_task.map_or((None, None), |(task, replay)| (Some(task), replay));
        let target = publication::PublicationTarget::new(tenant_id)?;
        let observed = match observed {
            Some(epoch) => epoch,
            None => publication::capture_publication_epoch(&self.base_path, &target)
                .map_err(|error| Self::admission_epoch_error(tenant_id, error))?,
        };
        let oplog = {
            let _admission = self.admit_oplog_generation(&target, observed)?;
            self.get_or_create_oplog_result(tenant_id)?
        };
        // Lifecycle fences can block an executor thread. Release admission before
        // awaiting finalization, then validate both the epoch and cached owner again.
        let mut permit = oplog.acquire_finalization().await?;
        let admission = self
            .admit_oplog_generation(&target, observed)
            .and_then(|guard| {
                if self
                    .get_oplog(tenant_id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &oplog))
                {
                    Ok(guard)
                } else {
                    Err(FlapjackError::Io(format!(
                        "oplog owner changed before append for index {tenant_id}"
                    )))
                }
            });
        let admission = match admission {
            Ok(guard) => guard,
            Err(error) => {
                permit.mark_safe();
                return Err(error);
            }
        };
        let immediately_committed = is_immediately_committed_op(op_type);
        let durability = if immediately_committed {
            AppendDurability::Synced
        } else {
            AppendDurability::Buffered
        };
        if let Some(task) = task {
            payload
                .as_object_mut()
                .ok_or_else(|| {
                    FlapjackError::InvalidDocument("metadata payload must be an object".into())
                })?
                .insert(
                    "_flapjack_task_id".into(),
                    serde_json::Value::String(task.into()),
                );
        }
        let expected = AppendedOperationIdentity {
            tenant_id: tenant_id.to_string(),
            op_type: op_type.to_string(),
            payload: payload.clone(),
        };
        let sequence = if let (Some(task), Some(source)) = (task, replay) {
            let origin =
                crate::index::oplog::OpLogOrigin::new(source.timestamp_ms, source.node_id.clone())
                    .with_origin_seq(source.seq);
            oplog
                .append_operations_for_task(
                    task,
                    vec![crate::index::oplog::OpLogOperation::replicated(
                        op_type, payload, origin,
                    )],
                )?
                .first()
                .ok_or_else(|| FlapjackError::Io("metadata append has no receipt".into()))?
                .seq
        } else {
            oplog.append(op_type, payload, durability)?
        };
        if immediately_committed && !deferred {
            permit.advance_committed_seq(sequence, std::iter::once(sequence))?;
        }
        if !deferred {
            permit.mark_safe();
        }
        Ok(OpLogAppendReceipt {
            oplog,
            sequence,
            expected,
            taskless_recovery_sequence: (immediately_committed && replay.is_none())
                .then_some(sequence),
            finalization: permit,
            _admission: Some(admission),
        })
    }

    fn admit_oplog_generation(
        &self,
        target: &publication::PublicationTarget,
        observed: publication::PublicationEpoch,
    ) -> Result<publication::PublicationEpochAdmissionGuard> {
        publication::try_validate_publication_epoch_admission(&self.base_path, target, observed)
            .map_err(|error| Self::admission_epoch_error(target.as_str(), error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{timeout, Duration};

    #[tokio::test]
    async fn guarded_copy_log_uses_source_fence_at_the_actual_append() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("source").unwrap();
        manager
            .add_documents_sync(
                "source",
                vec![crate::Document::from_json(
                    &serde_json::json!({"objectID":"kept","name":"Item"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        let held = manager
            .copy_index_requiring_source_held("source", "destination", None)
            .await
            .unwrap();
        assert!(held.copied());
        let payload = serde_json::json!({"source":"source","destination":"destination","scope":null,
            "source_settings":manager.get_settings("source").map(|settings|serde_json::to_value(settings.as_ref()).unwrap()),
            "source_rules":null,"source_synonyms":null});
        let entry = held.finish_log(payload.clone()).await.unwrap().unwrap();
        assert_eq!(entry.op_type, "copy_index");
        assert_eq!(entry.payload, payload);
        assert_eq!(
            crate::index::oplog::read_committed_seq(&tmp.path().join("source")),
            entry.seq
        );
        assert!(!publication::publication_admission_is_fenced(
            tmp.path(),
            &publication::PublicationTarget::new("source").unwrap()
        ));
        assert!(manager
            .get_document("destination", "kept")
            .unwrap()
            .is_some());
        manager.delete_tenant(&"source".to_owned()).await.unwrap();
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn metadata_oplog_waiting_append_rejects_quiesced_owner_without_pinning_lifecycle() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(tmp.path());
        let tenant_id = "metadata_waiting_append_quiesce".to_string();
        manager.create_tenant(&tenant_id).unwrap();
        let oplog = manager.get_or_create_oplog_result(&tenant_id).unwrap();
        let mut permit = oplog.acquire_finalization().await.unwrap();
        let append = manager.append_oplog(&tenant_id, "settings", serde_json::json!({}));
        tokio::pin!(append);
        assert!(futures::poll!(append.as_mut()).is_pending());
        let quiesce = timeout(Duration::from_secs(1), manager.quiesce_tenant(&tenant_id))
            .await
            .expect("waiting for finalization must not pin lifecycle admission")
            .unwrap();
        drop(quiesce);
        permit.mark_safe();
        drop(permit);
        assert!(
            append.await.is_err(),
            "a retired cached owner cannot append"
        );
        assert_eq!(oplog.current_seq(), 0);
        let mut old_owner_permit = oplog.acquire_finalization().await.unwrap();
        old_owner_permit.mark_safe();
        drop(old_owner_permit);
        let mut receipt = manager
            .append_oplog(&tenant_id, "settings", serde_json::json!({"retry": true}))
            .await
            .unwrap();
        let row = receipt.read_entry().unwrap();
        assert_eq!(row.seq, 1);
        assert_eq!(row.payload, serde_json::json!({"retry": true}));
    }

    fn active_segment_path(tenant_root: &std::path::Path) -> std::path::PathBuf {
        std::fs::read_dir(tenant_root.join("oplog"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap()
    }

    async fn settings_receipt(
        manager: &IndexManager,
        tenant_id: &str,
        payload: serde_json::Value,
    ) -> OpLogAppendReceipt {
        manager
            .append_oplog(tenant_id, "settings", payload)
            .await
            .unwrap()
    }

    /// Readback finds a row sealed by rotation, and still fails closed on a
    /// corrupt row when an older sealed segment exists.
    #[tokio::test]
    async fn metadata_readback_spans_sealed_segments_and_rejects_corrupt_tail_row() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tenant_id = "metadata_readback_sealed_segments";
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(tenant_id).unwrap();
        let mut first =
            settings_receipt(&manager, tenant_id, serde_json::json!({"first": true})).await;
        let oplog = manager.get_oplog(tenant_id).unwrap();
        oplog.rotate_segment_for_test().unwrap();
        assert_eq!(
            first.read_entry().unwrap().payload,
            serde_json::json!({"first": true})
        );
        drop(first);
        let mut second =
            settings_receipt(&manager, tenant_id, serde_json::json!({"second": true})).await;
        let tail = tmp
            .path()
            .join(tenant_id)
            .join("oplog")
            .join("segment_0002.jsonl");
        std::fs::write(&tail, b"corrupt\n").unwrap();
        assert!(
            second.read_entry().is_err(),
            "a corrupt tail row must fail readback"
        );
    }

    /// The bound itself: reading back the newest row opens only its own
    /// segment, never the sealed segments below it, including after trim has
    /// raised the retained floor. The floor row itself stays readable.
    #[tokio::test]
    async fn metadata_readback_skips_sealed_segments_below_its_row() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tenant_id = "metadata_readback_bound";
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(tenant_id).unwrap();
        let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
        for n in 1..=3 {
            let mut receipt =
                settings_receipt(&manager, tenant_id, serde_json::json!({"n": n})).await;
            receipt.read_entry().unwrap();
            drop(receipt);
            oplog.rotate_segment_for_test().unwrap();
        }
        assert_eq!(oplog.truncate_before(2).unwrap(), 1, "segment 1 is trimmed");
        let mut newest = settings_receipt(&manager, tenant_id, serde_json::json!({"n": 4})).await;
        oplog.take_read_segments();
        assert_eq!(newest.read_entry().unwrap().seq, 4);
        assert_eq!(
            oplog.take_read_segments(),
            1,
            "sealed segments 2 and 3 are skipped"
        );
        drop(newest);
        // Trimmed floor: segment 2 is now the oldest retained segment.
        assert_eq!(
            oplog.read_retained_row(2).unwrap().unwrap().payload,
            serde_json::json!({"n": 2})
        );
        assert!(
            oplog.read_retained_row(1).unwrap().is_none(),
            "trimmed row is absent"
        );
    }

    /// A sealed segment without a recorded maximum is parsed, not skipped.
    #[tokio::test]
    async fn metadata_readback_parses_a_sealed_segment_without_a_recorded_maximum() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tenant_id = "metadata_readback_missing_maximum";
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(tenant_id).unwrap();
        let oplog = manager.get_or_create_oplog_result(tenant_id).unwrap();
        let mut sealed =
            settings_receipt(&manager, tenant_id, serde_json::json!({"sealed": true})).await;
        oplog.rotate_segment_for_test().unwrap();
        oplog.forget_segment_maximum_for_test(1);
        assert_eq!(
            sealed.read_entry().unwrap().payload,
            serde_json::json!({"sealed": true})
        );
    }

    #[tokio::test]
    async fn metadata_oplog_failed_readback_blocks_appends_in_process_and_after_reopen() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tenant_id = "metadata_readback_failure_fails_closed".to_string();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(&tenant_id).unwrap();
        let mut receipt = manager
            .append_oplog(&tenant_id, "settings", serde_json::json!({"seed": true}))
            .await
            .unwrap();
        let oplog = manager.get_oplog(&tenant_id).unwrap();
        assert_eq!(oplog.committed_seq().unwrap(), Some(1));

        let segment_path = active_segment_path(&tmp.path().join(&tenant_id));
        let durable_row = std::fs::read(&segment_path).unwrap();
        std::fs::write(&segment_path, b"corrupt\n").unwrap();
        assert!(
            receipt.read_entry().is_err(),
            "a corrupt committed row must fail readback"
        );
        std::fs::write(&segment_path, durable_row).unwrap();
        assert_eq!(
            oplog.read_since(0).unwrap().len(),
            1,
            "the transient read failure must be repaired before restart"
        );

        let held_receipt_append = timeout(
            Duration::from_secs(5),
            manager.append_oplog(&tenant_id, "settings", serde_json::json!({"after": true})),
        )
        .await
        .expect("a failed readback must poison finalization instead of blocking on the permit");
        assert!(
            held_receipt_append.is_err(),
            "the live oplog must not stay writable after a failed readback"
        );
        drop(receipt);
        assert!(manager
            .append_oplog(
                &tenant_id,
                "settings",
                serde_json::json!({"after_drop": true})
            )
            .await
            .is_err());
        assert!(oplog.acquire_finalization().await.is_err());
        assert_eq!(oplog.committed_seq().unwrap(), Some(1));
        assert_eq!(oplog.current_seq(), 1);

        drop(oplog);
        drop(manager);
        let reopened = IndexManager::new(tmp.path());
        assert!(
            reopened
                .append_oplog(
                    &tenant_id,
                    "settings",
                    serde_json::json!({"reopened": true})
                )
                .await
                .is_err(),
            "the failed readback must keep the oplog fail-closed across restart"
        );
        let reopened_oplog = reopened.get_or_create_oplog_result(&tenant_id).unwrap();
        assert_eq!(
            reopened_oplog.current_seq(),
            0,
            "durable recovery must retract the receipt whose readback failed"
        );
        assert!(reopened_oplog.acquire_finalization().await.is_err());
        assert_eq!(
            crate::index::oplog::read_committed_seq(&tmp.path().join(&tenant_id)),
            1,
            "a failed publication must not advance the durable watermark"
        );
    }
}
