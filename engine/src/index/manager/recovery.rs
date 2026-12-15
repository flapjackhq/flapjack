use super::*;
#[cfg(test)]
use crate::index::oplog::read_committed_seq;
use crate::index::oplog::{
    read_checked_committed_seq, write_committed_seq, OpLogEntry, OpLogReceipt,
};

#[derive(Clone, Copy)]
pub(super) struct RecoverySeqWindow {
    pub(super) committed_seq: u64,
    pub(super) final_seq: u64,
    #[cfg(feature = "s3-snapshots")]
    pub(super) row_count: usize,
}

pub(super) struct RecoveryDocumentContext<'a> {
    pub(super) tenant_id: &'a str,
    pub(super) index: &'a Arc<Index>,
    pub(super) tenant_path: &'a Path,
    pub(super) seq_window: RecoverySeqWindow,
    pub(super) settings: Option<&'a IndexSettings>,
}

struct RecoveryWriterContext<'a> {
    tenant_id: &'a str,
    index: &'a Arc<Index>,
    settings: Option<&'a IndexSettings>,
    writer: &'a mut crate::index::ManagedIndexWriter,
    id_field: tantivy::schema::Field,
}

struct RecoveryDocumentPlan {
    receipt: OpLogReceipt,
    apply_effect: bool,
}

struct RecoveryOriginProofs {
    actions_by_task: HashMap<String, Vec<WriteAction>>,
}

impl RecoveryOriginProofs {
    fn load(tenant_id: &str, tenant_path: &Path) -> Result<Self> {
        let base_path = tenant_path.parent().ok_or_else(|| {
            FlapjackError::Tantivy(format!(
                "[RECOVERY {tenant_id}] tenant path has no data-root parent"
            ))
        })?;
        let store = WriteAdmissionStore::open(base_path, tenant_id)?;
        let actions_by_task = store
            .load_records()?
            .into_iter()
            .map(|record| (record.task_id, record.actions))
            .collect();
        Ok(Self { actions_by_task })
    }

    fn take_origin_seq(
        &mut self,
        entry: &OpLogEntry,
        object_id: Option<&str>,
        effect_digest: Option<[u8; 32]>,
    ) -> Option<u64> {
        let task_id = crate::index::oplog::payload_task_id(&entry.payload)?;
        let actions = self.actions_by_task.get_mut(task_id)?;
        let position = actions.iter().position(|action| {
            recovery_action_matches(action, entry.op_type.as_str(), object_id, effect_digest)
        })?;
        match actions.remove(position) {
            WriteAction::UpsertWithOrigin { origin, .. }
            | WriteAction::DeleteWithOrigin { origin, .. } => origin.origin_seq,
            WriteAction::Add(_) | WriteAction::Upsert(_) | WriteAction::Delete(_) => {
                Some(entry.seq)
            }
            WriteAction::UpsertNoLwwUpdate(_)
            | WriteAction::DeleteNoLwwUpdate(_)
            | WriteAction::Compact
            | WriteAction::RebuildFacets(_)
            | WriteAction::PartialUpdate(_) => None,
            #[cfg(feature = "s3-snapshots")]
            WriteAction::HaMetadata(_)
            | WriteAction::HaSettle
            | WriteAction::DeleteByQuery { .. } => None,
        }
    }
}

fn recovery_action_matches(
    action: &WriteAction,
    op_type: &str,
    object_id: Option<&str>,
    effect_digest: Option<[u8; 32]>,
) -> bool {
    match action {
        WriteAction::Add(document)
        | WriteAction::Upsert(document)
        | WriteAction::UpsertNoLwwUpdate(document)
        | WriteAction::UpsertWithOrigin { doc: document, .. } => {
            op_type == "upsert"
                && object_id == Some(document.id.as_str())
                && effect_digest == Some(crate::index::oplog::upsert_effect_digest(document))
        }
        WriteAction::Delete(action_object_id)
        | WriteAction::DeleteNoLwwUpdate(action_object_id)
        | WriteAction::DeleteWithOrigin {
            object_id: action_object_id,
            ..
        } => {
            op_type == "delete"
                && object_id == Some(action_object_id.as_str())
                && effect_digest
                    == Some(crate::index::oplog::delete_effect_digest(action_object_id))
        }
        // Never in an admission record (always admitted live).
        WriteAction::Compact | WriteAction::RebuildFacets(_) | WriteAction::PartialUpdate(_) => {
            false
        }
        #[cfg(feature = "s3-snapshots")]
        WriteAction::HaMetadata(_) | WriteAction::HaSettle | WriteAction::DeleteByQuery { .. } => {
            false
        }
    }
}

impl IndexManager {
    fn ha_recovery_enabled(&self, tenant_path: &Path) -> bool {
        #[cfg(feature = "s3-snapshots")]
        {
            self.ha_log().is_some()
                || (std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1")
                    && tenant_path.join(crate::index::ha_log::STATE_FILE).is_file())
        }
        #[cfg(not(feature = "s3-snapshots"))]
        {
            let _ = tenant_path;
            false
        }
    }

    /// Recover the uncommitted oplog tail for a tenant after startup.
    ///
    /// Config changes are restored first. Document changes then commit to Tantivy,
    /// update the durable object-version store in one transaction, and finally
    /// advance `committed_seq`. Any error before the final step leaves the tail
    /// replayable on the next startup.
    pub(super) fn recover_from_oplog(
        &self,
        tenant_id: &str,
        index: &Arc<Index>,
        tenant_path: &Path,
    ) -> Result<()> {
        let oplog_dir = tenant_path.join("oplog");
        if !oplog_dir.exists() {
            return Ok(());
        }
        let committed_seq = read_checked_committed_seq(tenant_path)?.unwrap_or(0);
        let oplog = self.get_or_create_oplog_result(tenant_id)?;
        let mut recovery_permit = oplog.acquire_recovery()?;

        #[cfg(feature = "s3-snapshots")]
        let bounded = self.ha_recovery_enabled(tenant_path);
        #[cfg(not(feature = "s3-snapshots"))]
        let bounded = false;
        let mut through = committed_seq;
        loop {
            #[cfg(feature = "s3-snapshots")]
            let ops = if bounded {
                crate::index::ha_log::task_numbers::recovery_window(&oplog, through)?
            } else {
                oplog.read_since(through)?
            };
            #[cfg(not(feature = "s3-snapshots"))]
            let ops = oplog.read_since(through)?;
            if ops.is_empty() {
                break;
            }
            Self::validate_recovery_sequence(tenant_id, through, &ops)?;
            tracing::info!(
                "[RECOVERY {}] replaying {} ops from seq {} (committed_seq={})",
                tenant_id,
                ops.len(),
                ops[0].seq,
                through
            );
            #[cfg(feature = "s3-snapshots")]
            if self.ha_recovery_enabled(tenant_path) {
                // Local durable rows may be newer than the remote journal.
                // Raise before any replay or admission can reuse their numbers.
                self.raise_ha_task_floor(crate::index::ha_log::task_numbers::max_number(&ops)?)?;
                self.recover_ha_settings(tenant_id, tenant_path, index, &ops)?;
            }
            self.replay_config_ops(tenant_id, tenant_path, &ops)?;
            let settings = self.load_settings_after_config(tenant_id, tenant_path)?;
            let document_ops: Vec<OpLogEntry> = ops
                .iter()
                .filter(|entry| {
                    Self::is_document_recovery_op(entry.op_type.as_str())
                        || (matches!(
                            entry.op_type.as_str(),
                            "clear_index" | "replace_stage_vectors" | "replace_commit"
                        ) && self.ha_recovery_enabled(tenant_path))
                })
                .cloned()
                .collect();
            let final_seq = ops.last().unwrap().seq;
            let seq_window = RecoverySeqWindow {
                committed_seq: through,
                final_seq,
                #[cfg(feature = "s3-snapshots")]
                row_count: ops.len(),
            };
            if document_ops.is_empty() {
                self.finish_config_only_recovery(tenant_id, tenant_path, seq_window, &ops)?;
            } else {
                self.recover_document_ops_with_frames(
                    RecoveryDocumentContext {
                        tenant_id,
                        index,
                        tenant_path,
                        seq_window,
                        settings: settings.as_ref(),
                    },
                    &document_ops,
                    &ops,
                )?;
            }
            through = final_seq;
            if !bounded {
                break;
            }
        }
        #[cfg(feature = "s3-snapshots")]
        if self.ha_recovery_enabled(tenant_path) {
            crate::index::ha_log::replace_commit::cleanup(tenant_path, through)?;
        }
        recovery_permit.mark_recovered()?;

        Ok(())
    }

    pub(super) fn is_document_recovery_op(op_type: &str) -> bool {
        matches!(op_type, "upsert" | "delete" | "clear")
    }

    fn validate_recovery_sequence(
        tenant_id: &str,
        committed_seq: u64,
        ops: &[OpLogEntry],
    ) -> Result<()> {
        let Some(first_entry) = ops.first() else {
            return Ok(());
        };
        if first_entry.seq <= committed_seq {
            return Err(FlapjackError::Tantivy(format!(
                "[RECOVERY {tenant_id}] oplog tail starts at seq {} at or before committed seq {committed_seq}",
                first_entry.seq
            )));
        }
        for entries in ops.windows(2) {
            let expected_seq = entries[0].seq.checked_add(1).ok_or_else(|| {
                FlapjackError::Tantivy(format!(
                    "[RECOVERY {tenant_id}] oplog sequence overflow after {}",
                    entries[0].seq
                ))
            })?;
            let entry = &entries[1];
            if entry.seq != expected_seq {
                return Err(FlapjackError::Tantivy(format!(
                    "[RECOVERY {tenant_id}] non-contiguous oplog tail: expected seq {expected_seq}, found {}",
                    entry.seq
                )));
            }
        }
        Ok(())
    }

    /// Advance the committed sequence number when only config ops were replayed (no
    /// document ops). No-ops if the final sequence has not advanced past the committed mark.
    fn finish_config_only_recovery(
        &self,
        tenant_id: &str,
        tenant_path: &Path,
        seq_window: RecoverySeqWindow,
        ops: &[OpLogEntry],
    ) -> Result<()> {
        if seq_window.final_seq <= seq_window.committed_seq {
            return Ok(());
        }

        let _ = ops;
        #[cfg(feature = "s3-snapshots")]
        if self.ha_recovery_enabled(tenant_path) {
            crate::index::ha_log::task_numbers::record_applied_tasks(
                self.get_existing_oplog(tenant_id)?.as_deref(),
                tenant_path,
                ops,
            )?;
        }
        write_committed_seq(tenant_path, seq_window.final_seq)?;
        tracing::info!(
            "[RECOVERY {}] applied config-only ops, new committed_seq={}",
            tenant_id,
            seq_window.final_seq
        );
        Ok(())
    }

    /// Replay configuration operations (settings, synonyms, rules) from oplog entries.
    /// Restores `settings.json` from the serialized payload; synonym and rule ops are
    /// currently skipped pending aggregation support.
    pub(super) fn replay_config_ops(
        &self,
        tenant_id: &str,
        tenant_path: &Path,
        ops: &[OpLogEntry],
    ) -> Result<()> {
        for entry in ops {
            #[cfg(feature = "s3-snapshots")]
            if self.ha_recovery_enabled(tenant_path)
                && crate::index::ha_log::metadata::is_metadata(&entry.op_type)
            {
                // Clear belongs to the document pass; HA settings have already
                // completed their native rebuild under the recovery permit.
                if !matches!(
                    entry.op_type.as_str(),
                    "clear_index" | "settings" | "replace_stage_vectors" | "replace_commit"
                ) {
                    crate::index::ha_log::metadata::Plan::prepare(
                        tenant_path,
                        &entry.op_type,
                        &entry.payload,
                    )?
                    .apply_entry(self, tenant_id, entry.seq)?;
                }
                continue;
            }
            match entry.op_type.as_str() {
                "settings" => {
                    let settings_path = tenant_path.join("settings.json");
                    let settings_json =
                        serde_json::to_string_pretty(&entry.payload).map_err(|error| {
                            FlapjackError::Tantivy(format!(
                                "[RECOVERY {}] failed to serialize settings payload: {}",
                                tenant_id, error
                            ))
                        })?;
                    crate::index::atomic_write_file(&settings_path, settings_json.as_bytes())
                        .map_err(|error| {
                            FlapjackError::Tantivy(format!(
                                "[RECOVERY {}] failed to write restored settings.json: {}",
                                tenant_id, error
                            ))
                        })?;
                    tracing::info!("[RECOVERY {}] restored settings.json from oplog", tenant_id);
                }
                op if op.starts_with("save_synonym") || op == "clear_synonyms" => {
                    // Synonyms handled by dedicated endpoints, reconstruct from current state
                    // For now, skip - proper implementation needs synonym aggregation
                }
                op if op.starts_with("save_rule") || op == "clear_rules" => {
                    // Rules handled by dedicated endpoints, reconstruct from current state
                    // For now, skip - proper implementation needs rules aggregation
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Load `IndexSettings` from the tenant's `settings.json` after config replay.
    /// Returns `None` with a warning if the file is missing.
    pub(super) fn load_settings_after_config(
        &self,
        tenant_id: &str,
        tenant_path: &Path,
    ) -> Result<Option<IndexSettings>> {
        let settings_path = tenant_path.join("settings.json");
        if settings_path.exists() {
            Ok(Some(IndexSettings::load(&settings_path)?))
        } else {
            tracing::warn!(
                "[RECOVERY {}] no settings.json after config phase - using defaults",
                tenant_id
            );
            Ok(None)
        }
    }

    /// Bounded private replay can retain one writer across the whole catch-up
    /// pass, without cloning or retaining the complete operation window.
    pub(super) fn replay_replacement_prefix_batch(
        &self,
        context: RecoveryDocumentContext<'_>,
        writer: &mut crate::index::ManagedIndexWriter,
        ops: &[OpLogEntry],
        destination_path: &Path,
    ) -> Result<Vec<OpLogReceipt>> {
        if self.ha_recovery_enabled(context.tenant_path) {
            return Err(FlapjackError::InvalidQuery(
                "HA replacement requires its canonical log owner".into(),
            ));
        }
        // The serving destination is accepting writes during private catch-up.
        // Startup recovery owns admission cleanup; opening another admission
        // store here would delete a live writer's temporary record. Replay only
        // committed canonical proofs (or an exact durable version fallback).
        // Uncommitted admission intent cannot authorize a committed overlay.

        let versions = crate::index::version_store::VersionStore::open(destination_path)?;
        let mut receipts = Vec::with_capacity(ops.len());
        for entry in ops {
            if matches!(entry.op_type.as_str(), "clear" | "clear_index") {
                receipts.push(OpLogReceipt {
                    seq: entry.seq,
                    object_id: None,
                    timestamp_ms: entry.timestamp_ms,
                    node_id: entry.node_id.clone(),
                    is_tombstone: false,
                    origin_seq: Some(entry.seq),
                    effect_digest: None,
                });
                continue;
            }
            let (id, digest, tombstone) =
                Self::recovery_document_identity(context.tenant_id, entry)?;
            let stable =
                crate::index::oplog::replication_origin_seq(&entry.payload).map_err(|error| {
                    FlapjackError::Tantivy(format!("invalid replacement origin proof: {error}"))
                })?;
            let origin = match stable {
                Some(origin) => Some(origin),
                None => versions.get(&id)?.and_then(|version| {
                    (version.timestamp_ms == entry.timestamp_ms
                        && version.node_id == entry.node_id
                        && version.tombstone == tombstone
                        && version.effect_digest == Some(digest))
                    .then_some(version.origin_seq)
                    .flatten()
                }),
            }
            .ok_or_else(|| {
                FlapjackError::Tantivy(format!(
                    "missing stable replacement origin proof for {id} at sequence {}",
                    entry.seq
                ))
            })?;
            receipts.push(OpLogReceipt {
                seq: entry.seq,
                object_id: Some(id),
                timestamp_ms: entry.timestamp_ms,
                node_id: entry.node_id.clone(),
                is_tombstone: tombstone,
                origin_seq: Some(origin),
                effect_digest: Some(digest),
            });
        }
        let id_field = context.index.inner().schema().get_field("_id").unwrap();
        let mut replay = RecoveryWriterContext {
            tenant_id: context.tenant_id,
            index: context.index,
            settings: context.settings,
            writer,
            id_field,
        };
        for entry in ops {
            self.recover_document_effect(&mut replay, entry)?;
        }
        Ok(receipts)
    }

    /// HA applies every canonical row in sequence. Ordinary recovery retains
    /// its durable Tantivy/version/watermark certification order.
    #[cfg(test)]
    pub(super) fn recover_document_ops(
        &self,
        context: RecoveryDocumentContext<'_>,
        ops: &[OpLogEntry],
    ) -> Result<()> {
        self.recover_document_ops_with_frames(context, ops, ops)
    }

    fn recover_document_ops_with_frames(
        &self,
        context: RecoveryDocumentContext<'_>,
        ops: &[OpLogEntry],
        all_ops: &[OpLogEntry],
    ) -> Result<()> {
        let _ = all_ops;
        #[cfg(feature = "s3-snapshots")]
        if self.ha_recovery_enabled(context.tenant_path) {
            use crate::index::write_queue::ha_rows::{apply_rows, ApplyRowsContext};
            let mut writer = context.index.writer()?;
            return apply_rows(
                ApplyRowsContext {
                    manager: self,
                    index: context.index,
                    writer: &mut writer,
                    tenant: context.tenant_id,
                    path: context.tenant_path,
                    settings: context.settings,
                    ha_context: None,
                },
                ops,
                || {
                    let actual = read_checked_committed_seq(context.tenant_path)?.unwrap_or(0);
                    if actual != context.seq_window.committed_seq
                        || actual.checked_add(context.seq_window.row_count as u64)
                            != Some(context.seq_window.final_seq)
                        || context.seq_window.final_seq <= actual
                    {
                        return Err(FlapjackError::Io(
                            "HA recovery watermark changed outside its permit".into(),
                        ));
                    }
                    // The strict reader validated the whole sequence window,
                    // including metadata. HA never selects effects by LWW proof.
                    crate::index::ha_log::task_numbers::record_applied_tasks(
                        self.get_existing_oplog(context.tenant_id)?.as_deref(),
                        context.tenant_path,
                        all_ops,
                    )?;
                    write_committed_seq(context.tenant_path, context.seq_window.final_seq)?;
                    Ok(())
                },
            );
        }
        let mut origin_proofs = RecoveryOriginProofs::load(context.tenant_id, context.tenant_path)?;
        let version_store = crate::index::version_store::VersionStore::open(context.tenant_path)?;
        let plans = self.prepare_recovery_document_plans(
            context.tenant_id,
            ops,
            &mut origin_proofs,
            &version_store,
        )?;
        #[cfg(feature = "vector-search")]
        let selected_vector_ops = ops
            .iter()
            .zip(&plans)
            .filter_map(|(entry, plan)| plan.apply_effect.then_some(entry.clone()))
            .collect::<Vec<_>>();
        let mut writer = context.index.writer()?;
        let schema = context.index.inner().schema();
        let id_field = schema.get_field("_id").unwrap();
        {
            let mut writer_context = RecoveryWriterContext {
                tenant_id: context.tenant_id,
                index: context.index,
                settings: context.settings,
                writer: &mut writer,
                id_field,
            };
            for (entry, plan) in ops.iter().zip(&plans) {
                if plan.apply_effect {
                    self.recover_document_effect(&mut writer_context, entry)?;
                }
            }
        }

        writer.commit()?;
        // Return the shared writer slot before the vector load and save below.
        drop(writer);
        // Replay runs under its caller's load lock; the caller builds after
        // releasing it (`get_or_load` on a separate thread).
        drop(context.index.reload()?);

        #[cfg(feature = "vector-search")]
        self.rebuild_vector_index(context.tenant_id, context.tenant_path, &selected_vector_ops);

        let receipts = plans
            .into_iter()
            .map(|plan| plan.receipt)
            .collect::<Vec<_>>();
        version_store.apply_receipts(&receipts)?;
        write_committed_seq(context.tenant_path, context.seq_window.final_seq)?;
        tracing::info!(
            "[RECOVERY {}] recovered {} document ops, new committed_seq={}",
            context.tenant_id,
            receipts.len(),
            context.seq_window.final_seq
        );
        Ok(())
    }

    fn prepare_recovery_document_plans(
        &self,
        tenant_id: &str,
        ops: &[OpLogEntry],
        origin_proofs: &mut RecoveryOriginProofs,
        version_store: &crate::index::version_store::VersionStore,
    ) -> Result<Vec<RecoveryDocumentPlan>> {
        use crate::index::version_store::{VersionProofComparison, VersionRecord};

        let mut plans = Vec::with_capacity(ops.len());
        let mut planned_versions: HashMap<String, VersionRecord> = HashMap::new();
        for entry in ops {
            if matches!(
                entry.op_type.as_str(),
                "clear" | "clear_index" | "replace_stage_vectors" | "replace_commit"
            ) {
                if matches!(
                    entry.op_type.as_str(),
                    "clear" | "clear_index" | "replace_commit"
                ) {
                    planned_versions.clear();
                }
                plans.push(RecoveryDocumentPlan {
                    receipt: OpLogReceipt {
                        seq: entry.seq,
                        object_id: None,
                        timestamp_ms: entry.timestamp_ms,
                        node_id: entry.node_id.clone(),
                        is_tombstone: false,
                        origin_seq: None,
                        effect_digest: None,
                    },
                    apply_effect: true,
                });
                continue;
            }

            let (object_id, effect_digest, is_tombstone) =
                Self::recovery_document_identity(tenant_id, entry)?;
            let stable_origin_seq = crate::index::oplog::replication_origin_seq(&entry.payload)
                .map_err(|error| {
                    FlapjackError::Tantivy(format!(
                        "[RECOVERY {tenant_id}] invalid origin proof at seq {}: {error}",
                        entry.seq
                    ))
                })?;
            let admission_origin_seq =
                origin_proofs.take_origin_seq(entry, Some(&object_id), Some(effect_digest));
            let durable = match planned_versions.get(&object_id) {
                Some(version) => Some((version.clone(), true)),
                None => version_store
                    .get(&object_id)?
                    .map(|version| (version, false)),
            };
            let origin_seq = match (stable_origin_seq, admission_origin_seq) {
                (Some(stable), Some(admission)) if stable != admission => {
                    return Err(FlapjackError::Tantivy(format!(
                        "[RECOVERY {tenant_id}] conflicting stable/admission origin proof for {object_id} at seq {}",
                        entry.seq
                    )));
                }
                (Some(stable), _) => stable,
                (None, Some(admission)) => admission,
                (None, None) => durable
                    .as_ref()
                    .and_then(|(version, _)| {
                        if version.timestamp_ms == entry.timestamp_ms
                            && version.node_id == entry.node_id
                            && version.tombstone == is_tombstone
                            && version.effect_digest == Some(effect_digest)
                        {
                            version.origin_seq
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| {
                        FlapjackError::Tantivy(format!(
                            "[RECOVERY {tenant_id}] missing stable origin proof for {object_id} at seq {}",
                            entry.seq
                        ))
                    })?,
            };
            let candidate =
                VersionRecord::new(entry.timestamp_ms, &entry.node_id, is_tombstone, entry.seq)
                    .with_origin_proof(origin_seq, effect_digest);
            let apply_effect = match durable {
                Some((existing, from_planned_tail)) => {
                    match candidate.compare_replication_proof(&existing) {
                        VersionProofComparison::Newer => {
                            planned_versions.insert(object_id.clone(), candidate.clone());
                            true
                        }
                        VersionProofComparison::Older => false,
                        VersionProofComparison::Exact => !from_planned_tail,
                        VersionProofComparison::Ambiguous => {
                            return Err(FlapjackError::Tantivy(format!(
                                "[RECOVERY {tenant_id}] ambiguous origin proof for {object_id} at seq {}",
                                entry.seq
                            )));
                        }
                    }
                }
                None => {
                    planned_versions.insert(object_id.clone(), candidate.clone());
                    true
                }
            };
            plans.push(RecoveryDocumentPlan {
                receipt: OpLogReceipt {
                    seq: entry.seq,
                    object_id: Some(object_id),
                    timestamp_ms: entry.timestamp_ms,
                    node_id: entry.node_id.clone(),
                    is_tombstone,
                    origin_seq: Some(origin_seq),
                    effect_digest: Some(effect_digest),
                },
                apply_effect,
            });
        }
        Ok(plans)
    }

    fn recover_document_effect(
        &self,
        context: &mut RecoveryWriterContext<'_>,
        entry: &OpLogEntry,
    ) -> Result<()> {
        match entry.op_type.as_str() {
            "upsert" => {
                self.recover_upsert_entry(context, entry)?;
            }
            "delete" => {
                Self::recover_delete_entry(context, entry)?;
            }
            "clear" | "clear_index" => {
                context.writer.delete_all_documents()?;
            }
            #[cfg(feature = "s3-snapshots")]
            "replace_stage_vectors" => {
                crate::index::ha_log::metadata::Plan::prepare(
                    &self.base_path.join(context.tenant_id),
                    &entry.op_type,
                    &entry.payload,
                )?
                .apply_entry(self, context.tenant_id, entry.seq)?;
            }
            #[cfg(feature = "s3-snapshots")]
            "replace_commit" => {
                let commit = serde_json::from_value(entry.payload.clone())?;
                crate::index::write_queue::ha_replace::apply(
                    self,
                    context.index,
                    context.writer,
                    context.settings,
                    context.tenant_id,
                    crate::index::write_queue::ha_replace::RecordedCommit {
                        commit: &commit,
                        sequence: entry.seq,
                        context: None,
                    },
                )?;
                self.invalidate_facet_cache(context.tenant_id);
            }
            _ => {
                return Err(FlapjackError::Tantivy(format!(
                    "[RECOVERY {}] non-document op '{}' reached document recovery at seq {}",
                    context.tenant_id, entry.op_type, entry.seq
                )));
            }
        }
        Ok(())
    }

    fn recovery_document_identity(
        tenant_id: &str,
        entry: &OpLogEntry,
    ) -> Result<(String, [u8; 32], bool)> {
        match entry.op_type.as_str() {
            "upsert" => {
                let body = entry
                    .payload
                    .get("body")
                    .ok_or_else(|| Self::invalid_recovery_entry(tenant_id, entry, "body"))?;
                let document = crate::types::Document::from_json(body).map_err(|error| {
                    FlapjackError::Tantivy(format!(
                        "[RECOVERY {tenant_id}] failed to parse document at seq {}: {error}",
                        entry.seq
                    ))
                })?;
                Ok((
                    document.id.clone(),
                    crate::index::oplog::upsert_effect_digest(&document),
                    false,
                ))
            }
            "delete" => {
                let object_id = entry
                    .payload
                    .get("objectID")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| Self::invalid_recovery_entry(tenant_id, entry, "objectID"))?;
                Ok((
                    object_id.to_string(),
                    crate::index::oplog::delete_effect_digest(object_id),
                    true,
                ))
            }
            _ => Err(FlapjackError::Tantivy(format!(
                "[RECOVERY {tenant_id}] unsupported proof operation '{}' at seq {}",
                entry.op_type, entry.seq
            ))),
        }
    }

    fn recover_upsert_entry(
        &self,
        context: &mut RecoveryWriterContext<'_>,
        entry: &OpLogEntry,
    ) -> Result<String> {
        let body = entry
            .payload
            .get("body")
            .ok_or_else(|| Self::invalid_recovery_entry(context.tenant_id, entry, "body"))?;
        let document = crate::types::Document::from_json(body).map_err(|error| {
            FlapjackError::Tantivy(format!(
                "[RECOVERY {}] failed to parse document at seq {}: {}",
                context.tenant_id, entry.seq, error
            ))
        })?;
        let object_id = document.id.clone();
        let tantivy_document = context
            .index
            .converter()
            .to_tantivy(&document, context.settings)
            .map_err(|error| {
                FlapjackError::Tantivy(format!(
                    "[RECOVERY {}] failed to convert document '{}' at seq {}: {}",
                    context.tenant_id, object_id, entry.seq, error
                ))
            })?;
        context
            .writer
            .delete_term(tantivy::Term::from_field_text(context.id_field, &object_id));
        context.writer.add_document(tantivy_document)?;
        Ok(object_id)
    }

    fn recover_delete_entry(
        context: &mut RecoveryWriterContext<'_>,
        entry: &OpLogEntry,
    ) -> Result<String> {
        let object_id = entry
            .payload
            .get("objectID")
            .and_then(|value| value.as_str())
            .ok_or_else(|| Self::invalid_recovery_entry(context.tenant_id, entry, "objectID"))?;
        context
            .writer
            .delete_term(tantivy::Term::from_field_text(context.id_field, object_id));
        Ok(object_id.to_string())
    }

    fn invalid_recovery_entry(
        tenant_id: &str,
        entry: &OpLogEntry,
        missing_field: &str,
    ) -> FlapjackError {
        FlapjackError::Tantivy(format!(
            "[RECOVERY {tenant_id}] {} at seq {} is missing required {missing_field}",
            entry.op_type, entry.seq
        ))
    }

    /// Apply replayed oplog entries (upsert, delete, clear) on top of the persisted
    /// vectors. Persists the result to disk only if any vectors were modified.
    #[cfg(feature = "vector-search")]
    pub(super) fn rebuild_vector_index(
        &self,
        tenant_id: &str,
        tenant_path: &Path,
        ops: &[OpLogEntry],
    ) {
        if let Err(error) = self.rebuild_vector_index_inner(tenant_id, tenant_path, ops, true) {
            tracing::warn!(%error, tenant_id, "failed to save recovered vectors");
        }
    }

    #[cfg(feature = "vector-search")]
    fn rebuild_vector_index_inner(
        &self,
        tenant_id: &str,
        tenant_path: &Path,
        ops: &[OpLogEntry],
        publish_cache: bool,
    ) -> Result<()> {
        // `ops` is a tail above committed_seq: start from the vectors an
        // ordinary load would publish, or the save below would replace every
        // vector committed before the tail. A tail without vector effects
        // leaves that load to `load_vector_index`.
        let mut vector_index = ops
            .iter()
            .any(|entry| entry.op_type != "upsert" || !Self::recovered_vectors(entry).is_empty())
            .then(|| Self::read_vector_index(tenant_id, tenant_path))
            .flatten();
        let mut vectors_modified = false;
        let ha_recovery = self.ha_recovery_enabled(tenant_path);

        for entry in ops {
            vectors_modified |=
                Self::apply_vector_recovery_entry(tenant_id, entry, &mut vector_index, ha_recovery);
        }

        if vectors_modified {
            self.persist_rebuilt_vector_index(tenant_id, tenant_path, vector_index, publish_cache)?;
        } else if let Some(loaded) = vector_index.filter(|index| publish_cache && !index.is_empty())
        {
            // Loaded for the tail but unchanged by it: publish it, not read it twice.
            self.set_vector_index(tenant_id, loaded);
        }
        Ok(())
    }

    /// Remove a tenant's persisted vectors folder; a missing one is not an error.
    pub(super) fn remove_persisted_vectors(tenant_path: &Path) -> Result<()> {
        let vectors = tenant_path.join(crate::index::write_queue::PERSISTED_VECTORS_DIR);
        match std::fs::remove_dir_all(vectors) {
            Ok(()) => crate::index::utils::sync_directory(tenant_path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    #[cfg(feature = "vector-search")]
    pub(super) fn apply_vector_recovery_entry(
        tenant_id: &str,
        entry: &OpLogEntry,
        vector_index: &mut Option<crate::vector::index::VectorIndex>,
        ha_recovery: bool,
    ) -> bool {
        match entry.op_type.as_str() {
            "upsert" => Self::recover_vectors_from_upsert(tenant_id, entry, vector_index),
            "delete" => Self::recover_vector_delete(entry, vector_index),
            "clear" => Self::recover_vector_clear(vector_index),
            "clear_index" | "replace_commit" if ha_recovery => {
                *vector_index = None;
                true
            }
            _ => false,
        }
    }

    /// Extract `_vectors` from an upsert oplog entry's body and add each named vector
    /// to the VectorIndex, creating the index on first use with cosine similarity.
    #[cfg(feature = "vector-search")]
    fn recover_vectors_from_upsert(
        tenant_id: &str,
        entry: &OpLogEntry,
        vector_index: &mut Option<crate::vector::index::VectorIndex>,
    ) -> bool {
        let Some(object_id) = Self::recovery_object_id(entry) else {
            return false;
        };

        let mut vectors_modified = false;
        for vector in Self::recovered_vectors(entry) {
            let vector_store = vector_index.get_or_insert_with(|| {
                crate::vector::index::VectorIndex::new(vector.len(), usearch::ffi::MetricKind::Cos)
                    .expect("failed to create VectorIndex during recovery")
            });
            match vector_store.add(object_id, &vector) {
                Ok(()) => vectors_modified = true,
                Err(error) => tracing::warn!(
                    "[RECOVERY {}] failed to add vector for '{}': {}",
                    tenant_id,
                    object_id,
                    error
                ),
            }
        }
        vectors_modified
    }

    #[cfg(feature = "vector-search")]
    fn recover_vector_delete(
        entry: &OpLogEntry,
        vector_index: &mut Option<crate::vector::index::VectorIndex>,
    ) -> bool {
        let Some(vector_store) = vector_index.as_mut() else {
            return false;
        };
        let Some(object_id) = Self::recovery_object_id(entry) else {
            return false;
        };
        vector_store.remove(object_id).is_ok()
    }

    #[cfg(feature = "vector-search")]
    fn recover_vector_clear(vector_index: &mut Option<crate::vector::index::VectorIndex>) -> bool {
        let Some(vector_store) = vector_index.as_ref() else {
            return false;
        };
        *vector_index = Some(
            crate::vector::index::VectorIndex::new(
                vector_store.dimensions(),
                usearch::ffi::MetricKind::Cos,
            )
            .expect("failed to create VectorIndex during recovery clear"),
        );
        true
    }

    #[cfg(feature = "vector-search")]
    pub(super) fn recovery_object_id(entry: &OpLogEntry) -> Option<&str> {
        entry
            .payload
            .get("objectID")
            .and_then(|value| value.as_str())
    }

    #[cfg(feature = "vector-search")]
    fn recovered_vectors(entry: &OpLogEntry) -> Vec<Vec<f32>> {
        entry
            .payload
            .get("body")
            .and_then(|body| body.get("_vectors"))
            .and_then(|vectors| vectors.as_object())
            .into_iter()
            .flat_map(|vectors| vectors.values())
            .filter_map(Self::recovered_vector_values)
            .collect()
    }

    #[cfg(feature = "vector-search")]
    fn recovered_vector_values(vector_value: &serde_json::Value) -> Option<Vec<f32>> {
        let raw_values = vector_value.as_array()?;
        let vector: Vec<f32> = raw_values
            .iter()
            .filter_map(|value| value.as_f64().map(|float| float as f32))
            .collect();
        (vector.len() == raw_values.len() && !vector.is_empty()).then_some(vector)
    }

    /// Save the rebuilt VectorIndex to the tenant's `vectors/` directory and register
    /// it in the in-memory map. Logs a warning on save failure.
    #[cfg(feature = "vector-search")]
    pub(super) fn save_rebuilt_vector_index(
        tenant_path: &Path,
        vector_store: &crate::vector::index::VectorIndex,
    ) -> Result<()> {
        vector_store
            .save(&tenant_path.join("vectors"))
            .map_err(|error| FlapjackError::Io(error.to_string()))
    }

    #[cfg(feature = "vector-search")]
    pub(super) fn persist_rebuilt_vector_index(
        &self,
        tenant_id: &str,
        tenant_path: &Path,
        vector_index: Option<crate::vector::index::VectorIndex>,
        publish_cache: bool,
    ) -> Result<()> {
        let Some(vector_store) = vector_index else {
            return Ok(());
        };

        if let Err(error) = Self::save_rebuilt_vector_index(tenant_path, &vector_store) {
            if !publish_cache {
                return Err(FlapjackError::Io(error.to_string()));
            }
            // Ordinary recovery retains its existing log-and-publish policy.
            tracing::warn!(%error, tenant_id, "failed to save recovered vector index");
        }
        let vector_count = vector_store.len();
        if publish_cache {
            self.set_vector_index(tenant_id, vector_store);
        }
        tracing::info!(
            "[RECOVERY {}] rebuilt vector index from oplog ({} vectors)",
            tenant_id,
            vector_count
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    async fn assert_restart_clear_tail(save_after_clear: bool) {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = super::IndexManager::new(temp_dir.path());
        manager.create_tenant("clear-recovery").unwrap();
        let path = temp_dir.path().join("clear-recovery");
        let index = manager.get_or_load("clear-recovery").unwrap();
        let log = manager
            .get_or_create_oplog_result("clear-recovery")
            .unwrap();
        log.append_operations_for_task("before-clear", vec![crate::index::oplog::OpLogOperation::replicated(
            "upsert", serde_json::json!({"objectID":"must-be-gone","body":{"objectID":"must-be-gone","title":"old"}}),
            crate::index::oplog::OpLogOrigin::new(1000, "source").with_origin_seq(1),
        )]).unwrap();
        log.append(
            "clear",
            serde_json::json!({}),
            crate::index::oplog::AppendDurability::Synced,
        )
        .unwrap();
        if save_after_clear {
            log.append_operations_for_task("after-clear", vec![OpLogOperation::replicated(
                "upsert", serde_json::json!({"objectID":"must-be-gone","body":{"objectID":"must-be-gone","title":"after-clear"}}),
                OpLogOrigin::new(2000,"source").with_origin_seq(3),
            )]).unwrap();
        }
        drop(log);
        drop(index);
        drop(manager);
        let restarted = super::IndexManager::new(temp_dir.path());
        let index = restarted.get_or_load("clear-recovery").unwrap();
        assert_eq!(
            index.reader().searcher().num_docs(),
            u64::from(save_after_clear),
            "clear must discard the preceding uncommitted upsert"
        );
        let doc = restarted
            .get_document("clear-recovery", "must-be-gone")
            .unwrap();
        if save_after_clear {
            assert_eq!(doc.unwrap().to_json()["title"], "after-clear");
        } else {
            assert!(doc.is_none());
        }
        assert_eq!(
            crate::index::oplog::read_committed_seq(&path),
            if save_after_clear { 3 } else { 2 }
        );
    }
    #[tokio::test]
    async fn ordinary_recovery_clear_discards_uncommitted_tail_adds() {
        assert_restart_clear_tail(false).await;
    }

    #[tokio::test]
    async fn ordinary_recovery_clear_then_same_id_save_has_one_record() {
        assert_restart_clear_tail(true).await;
    }

    use super::*;
    use crate::index::oplog::{OpLogOperation, OpLogOrigin};
    use crate::index::version_store::{VersionRecord, VersionStore};
    use tempfile::TempDir;

    #[cfg(feature = "s3-snapshots")]
    #[tokio::test]
    #[serial_test::serial]
    async fn ha_restart_clear_index_discards_prior_adds_and_keeps_later_save() {
        struct Flag(Option<std::ffi::OsString>);
        impl Drop for Flag {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("FLAPJACK_HA_S3_LOG", v),
                    None => std::env::remove_var("FLAPJACK_HA_S3_LOG"),
                }
            }
        }
        let _flag = Flag(std::env::var_os("FLAPJACK_HA_S3_LOG"));
        std::env::set_var("FLAPJACK_HA_S3_LOG", "1");
        for save_after_clear in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let manager = IndexManager::new(root.path());
            let tenant = "ha-clear-restart";
            manager.create_tenant(tenant).unwrap();
            let path = root.path().join(tenant);
            std::fs::write(path.join(crate::index::ha_log::STATE_FILE), b"{}").unwrap();
            let log = manager.get_or_create_oplog_result(tenant).unwrap();
            let mut rows = vec![
                OpLogOperation::replicated(
                    "upsert",
                    serde_json::json!({"objectID":"same","body":{"objectID":"same","title":"before-clear"}}),
                    OpLogOrigin::new(1, "source").with_origin_seq(1),
                ),
                OpLogOperation::replicated(
                    "clear_index",
                    serde_json::json!({"index_name":tenant}),
                    OpLogOrigin::new(2, "source").with_origin_seq(2),
                ),
            ];
            if save_after_clear {
                rows.push(OpLogOperation::replicated("upsert",serde_json::json!({"objectID":"same","body":{"objectID":"same","title":"after-clear"}}),OpLogOrigin::new(3,"source").with_origin_seq(3)));
            }
            log.append_operations_for_task("ha-restart-clear", rows)
                .unwrap();
            drop(log);
            drop(manager);
            let restarted = IndexManager::new(root.path());
            let index = restarted.get_or_load(tenant).unwrap();
            assert_eq!(
                index.reader().searcher().num_docs(),
                u64::from(save_after_clear),
                "save_after_clear={save_after_clear}"
            );
            let doc = restarted.get_document(tenant, "same").unwrap();
            if save_after_clear {
                assert_eq!(doc.unwrap().to_json()["title"], "after-clear");
            } else {
                assert!(doc.is_none());
            }
            assert_eq!(
                crate::index::oplog::read_committed_seq(&path),
                if save_after_clear { 3 } else { 2 }
            );
            restarted.graceful_shutdown().await;
        }
    }

    async fn assert_delete_only_clear_restart(ha: bool, single_legacy_delete: bool) {
        struct Flag(Option<std::ffi::OsString>);
        impl Drop for Flag {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("FLAPJACK_HA_S3_LOG", v),
                    None => std::env::remove_var("FLAPJACK_HA_S3_LOG"),
                }
            }
        }
        let _flag = Flag(std::env::var_os("FLAPJACK_HA_S3_LOG"));
        if ha {
            std::env::set_var("FLAPJACK_HA_S3_LOG", "1");
        } else {
            std::env::remove_var("FLAPJACK_HA_S3_LOG");
        }
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let tenant = "delete-only-clear-restart";
        manager.create_tenant(tenant).unwrap();
        let path = root.path().join(tenant);
        #[cfg(feature = "s3-snapshots")]
        if ha {
            std::fs::write(path.join(crate::index::ha_log::STATE_FILE), b"{}").unwrap();
        }
        let ids = if single_legacy_delete {
            vec!["same"]
        } else {
            vec!["a", "b", "same"]
        };
        let mut rows = Vec::new();
        for id in ids {
            let seq = rows.len() as u64 + 1;
            rows.push(OpLogOperation::replicated(
                "delete",
                serde_json::json!({"objectID":id}),
                OpLogOrigin::new(if single_legacy_delete { 1000 } else { seq }, "source")
                    .with_origin_seq(seq),
            ));
        }
        let seq = rows.len() as u64 + 1;
        rows.push(OpLogOperation::replicated(
            if ha { "clear_index" } else { "clear" },
            serde_json::json!({"index_name":tenant}),
            OpLogOrigin::new(seq, "source").with_origin_seq(seq),
        ));
        let seq = rows.len() as u64 + 1;
        // A legacy clear must also discard the planner's pre-clear tombstone.
        rows.push(OpLogOperation::replicated(
            "upsert",
            serde_json::json!({"objectID":"same","body":{"objectID":"same","title":"after-clear"}}),
            OpLogOrigin::new(if single_legacy_delete { 500 } else { seq }, "source")
                .with_origin_seq(seq),
        ));
        let log = manager.get_or_create_oplog_result(tenant).unwrap();
        log.append_operations_for_task("delete-only-clear", rows)
            .unwrap();
        drop(log);
        drop(manager);
        let restarted = IndexManager::new(root.path());
        let index = restarted.get_or_load(tenant).unwrap();
        assert_eq!(
            index.reader().searcher().num_docs(),
            1,
            "ha={ha},single_legacy_delete={single_legacy_delete}"
        );
        assert_eq!(
            restarted
                .get_document(tenant, "same")
                .unwrap()
                .unwrap()
                .to_json()["title"],
            "after-clear"
        );
        assert_eq!(crate::index::oplog::read_committed_seq(&path), seq);
        restarted.graceful_shutdown().await;
    }

    #[cfg(feature = "s3-snapshots")]
    #[tokio::test]
    #[serial_test::serial]
    async fn ha_restart_delete_only_clear_keeps_later_save() {
        assert_delete_only_clear_restart(true, false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordinary_restart_delete_only_clear_keeps_later_save() {
        assert_delete_only_clear_restart(false, false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordinary_restart_single_delete_clear_discards_preclear_planned_tombstone() {
        assert_delete_only_clear_restart(false, true).await;
    }

    #[tokio::test]
    async fn replacement_prefix_does_not_recover_the_live_admission_directory() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("live").unwrap();
        let live = root.path().join("live");
        let admission = live.join(crate::index::write_queue::admission::WRITE_ADMISSION_DIR);
        std::fs::create_dir_all(&admission).unwrap();
        let in_flight = admission.join("00000000000000000099.tmp");
        std::fs::write(&in_flight, b"live writer owns this incomplete admission").unwrap();
        let private = tempfile::tempdir().unwrap();
        let index = Arc::new(
            crate::index::Index::create(
                private.path(),
                crate::index::schema::Schema::builder().build(),
            )
            .unwrap(),
        );
        let mut writer = index.writer().unwrap();
        let document = crate::types::Document::from_json(&serde_json::json!({
            "objectID":"committed", "title":"canonical body"
        }))
        .unwrap();
        let log = OpLog::open(&live.join("oplog"), "live", "source").unwrap();
        log.append_operations_for_task(
            "committed-task",
            vec![OpLogOperation::replicated(
                "upsert",
                serde_json::json!({"objectID":"committed","body":document.to_json()}),
                OpLogOrigin::new(5_000, "source").with_origin_seq(91),
            )],
        )
        .unwrap();
        let rows = log.read_since(0).unwrap();
        let receipts = manager
            .replay_replacement_prefix_batch(
                RecoveryDocumentContext {
                    tenant_id: "live",
                    index: &index,
                    tenant_path: private.path(),
                    seq_window: RecoverySeqWindow {
                        committed_seq: 0,
                        final_seq: 1,
                        #[cfg(feature = "s3-snapshots")]
                        row_count: 1,
                    },
                    settings: None,
                },
                &mut writer,
                &rows,
                &live,
            )
            .unwrap();
        assert_eq!(receipts[0].origin_seq, Some(91));
        assert_eq!(
            std::fs::read(&in_flight).unwrap(),
            b"live writer owns this incomplete admission",
            "private replay must not delete a live writer's admission temp file"
        );
        writer.commit().unwrap();
        index.reload().unwrap().build();
        assert_eq!(index.reader().searcher().num_docs(), 1);
        drop(writer);
        manager.graceful_shutdown().await;
    }

    #[test]
    fn replication_origin_proof_recovery_resolves_source_seq_from_admission() {
        let document = crate::types::Document::from_json(&serde_json::json!({
            "objectID": "recovered",
            "title": "accepted body"
        }))
        .unwrap();
        let mut proofs = RecoveryOriginProofs {
            actions_by_task: HashMap::from([(
                "task-1".to_string(),
                vec![WriteAction::UpsertWithOrigin {
                    doc: document.clone(),
                    origin: ReplicatedWriteOrigin::new(5_000, "source-node".to_string())
                        .with_origin_seq(91),
                }],
            )]),
        };
        let entry = OpLogEntry {
            seq: 7,
            timestamp_ms: 5_000,
            node_id: "source-node".to_string(),
            tenant_id: "tenant".to_string(),
            op_type: "upsert".to_string(),
            payload: serde_json::json!({
                "objectID": "recovered",
                "body": document.to_json(),
                "_flapjack_task_id": "task-1"
            }),
        };
        let digest = crate::index::oplog::operation_effect_digest("upsert", &entry.payload);

        assert_eq!(
            proofs.take_origin_seq(&entry, Some("recovered"), digest),
            Some(91),
            "recovery must preserve source seq rather than destination oplog seq"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replication_origin_proof_recovery_refuses_unproven_or_contradictory_tail() {
        for (case, seed_contradictory_version) in
            [("missing-proof", false), ("contradictory-proof", true)]
        {
            let temp_dir = TempDir::new().unwrap();
            let tenant_id = format!("recovery-{case}");
            let tenant_path = temp_dir.path().join(&tenant_id);
            std::fs::create_dir_all(&tenant_path).unwrap();
            let schema = crate::index::schema::Schema::builder().build();
            let index = Arc::new(crate::index::Index::create(&tenant_path, schema).unwrap());
            IndexSettings::default()
                .save(tenant_path.join("settings.json"))
                .unwrap();
            let document = crate::types::Document::from_json(&serde_json::json!({
                "objectID": "unproven-tail",
                "title": "must not recover without exact origin proof"
            }))
            .unwrap();
            let oplog = OpLog::open(&tenant_path.join("oplog"), &tenant_id, "local-node").unwrap();
            oplog
                .append_operations_for_task(
                    "unproven-recovery-task",
                    vec![OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({
                            "objectID": document.id.clone(),
                            "body": document.to_json()
                        }),
                        OpLogOrigin::new(5_000, "source-node"),
                    )],
                )
                .unwrap();
            drop(oplog);

            let expected_existing = seed_contradictory_version.then(|| {
                VersionRecord::new(5_000, "source-node", false, 1).with_origin_proof(91, [0xaa; 32])
            });
            if let Some(version) = expected_existing.as_ref() {
                assert!(VersionStore::open(&tenant_path)
                    .unwrap()
                    .upsert("unproven-tail", version)
                    .unwrap());
            }

            let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
            let error = manager
                .recover_from_oplog(&tenant_id, &index, &tenant_path)
                .expect_err("an unproven replicated tail must fail before mutation");

            assert!(
                error.to_string().contains("origin") || error.to_string().contains("proof"),
                "{case} refusal must identify missing or contradictory origin proof: {error}"
            );
            assert_eq!(read_committed_seq(&tenant_path), 0, "{case}");
            assert_eq!(index.reader().searcher().num_docs(), 0, "{case}");
            assert_eq!(
                VersionStore::open(&tenant_path)
                    .unwrap()
                    .get("unproven-tail")
                    .unwrap(),
                expected_existing,
                "{case} must leave durable version evidence unchanged"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replication_origin_proof_recovery_accepts_already_durable_exact_complete_version() {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "recovery-exact-durable-proof";
        let tenant_path = temp_dir.path().join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let index = Arc::new(crate::index::Index::create(&tenant_path, schema).unwrap());
        IndexSettings::default()
            .save(tenant_path.join("settings.json"))
            .unwrap();
        let document = crate::types::Document::from_json(&serde_json::json!({
            "objectID": "exact-tail",
            "title": "durable exact effect"
        }))
        .unwrap();
        let oplog = OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node").unwrap();
        oplog
            .append_operations_for_task(
                "exact-recovery-task",
                vec![OpLogOperation::replicated(
                    "upsert",
                    serde_json::json!({
                        "objectID": document.id.clone(),
                        "body": document.to_json()
                    }),
                    OpLogOrigin::new(6_000, "source-node"),
                )],
            )
            .unwrap();
        drop(oplog);
        let exact_version = VersionRecord::new(6_000, "source-node", false, 1)
            .with_origin_proof(92, crate::index::oplog::upsert_effect_digest(&document));
        assert!(VersionStore::open(&tenant_path)
            .unwrap()
            .upsert("exact-tail", &exact_version)
            .unwrap());

        let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
        manager
            .recover_from_oplog(tenant_id, &index, &tenant_path)
            .expect("an already-durable exact complete version may finish recovery safely");

        assert_eq!(read_committed_seq(&tenant_path), 1);
        assert_eq!(index.reader().searcher().num_docs(), 1);
        assert_eq!(
            VersionStore::open(&tenant_path)
                .unwrap()
                .get("exact-tail")
                .unwrap(),
            Some(exact_version)
        );
    }

    #[cfg(feature = "vector-search")]
    #[tokio::test(flavor = "current_thread")]
    async fn olr_vector_recovery_applies_only_selected_document_plans() {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "olr-selected-vector-recovery";
        let tenant_path = temp_dir.path().join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let _index = crate::index::Index::create(&tenant_path, schema).unwrap();
        IndexSettings::default()
            .save(tenant_path.join("settings.json"))
            .unwrap();
        let newer_document = crate::types::Document::from_json(&serde_json::json!({
            "objectID": "same-doc",
            "title": "newer-a",
            "_vectors": {"default": [1.0, 0.0, 0.0]}
        }))
        .unwrap();
        let older_document = crate::types::Document::from_json(&serde_json::json!({
            "objectID": "same-doc",
            "title": "older-b",
            "_vectors": {"default": [0.0, 1.0, 0.0]}
        }))
        .unwrap();
        let oplog = OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node").unwrap();
        oplog
            .append_operations_for_task(
                "olr-vector-recovery",
                vec![
                    OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({
                            "objectID": "same-doc",
                            "body": newer_document.to_json()
                        }),
                        OpLogOrigin::new(2_000, "source-node").with_origin_seq(20),
                    ),
                    OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({
                            "objectID": "same-doc",
                            "body": older_document.to_json()
                        }),
                        OpLogOrigin::new(1_000, "source-node").with_origin_seq(10),
                    ),
                ],
            )
            .unwrap();
        write_committed_seq(&tenant_path, 0).unwrap();
        drop(oplog);
        drop(_index);

        let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
        manager.get_or_load(tenant_id).unwrap();

        let recovered = manager
            .get_document(tenant_id, "same-doc")
            .unwrap()
            .expect("the selected newer document must be searchable");
        assert!(matches!(
            recovered.fields.get("title"),
            Some(crate::types::FieldValue::Text(value)) if value == "newer-a"
        ));
        assert_eq!(
            manager.get_object_version(tenant_id, "same-doc").unwrap(),
            Some(
                VersionRecord::new(2_000, "source-node", false, 1).with_origin_proof(
                    20,
                    crate::index::oplog::upsert_effect_digest(&newer_document),
                ),
            )
        );
        let vector_index = manager
            .get_vector_index(tenant_id)
            .expect("the selected document vector must be recovered");
        assert_eq!(
            vector_index.read().unwrap().get("same-doc").unwrap(),
            Some(vec![1.0, 0.0, 0.0]),
            "an older skipped document plan must not overwrite the selected vector effect"
        );
        assert_eq!(read_committed_seq(&tenant_path), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_replays_after_committed_seq_into_version_store() {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "durable_recovery";
        let tenant_path = temp_dir.path().join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let index = Arc::new(crate::index::Index::create(&tenant_path, schema).unwrap());
        IndexSettings::default()
            .save(tenant_path.join("settings.json"))
            .unwrap();

        let oplog = OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node").unwrap();
        oplog
            .append_operations_for_task(
                "recovery-task",
                vec![
                    OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({
                            "objectID": "already-committed",
                            "body": {"objectID": "already-committed", "title": "Committed"}
                        }),
                        OpLogOrigin::new(1000, "node-a").with_origin_seq(1),
                    ),
                    OpLogOperation::replicated(
                        "upsert",
                        serde_json::json!({
                            "objectID": "recovered-upsert",
                            "body": {"objectID": "recovered-upsert", "title": "Recovered"}
                        }),
                        OpLogOrigin::new(5000, "node-b").with_origin_seq(2),
                    ),
                    OpLogOperation::replicated(
                        "delete",
                        serde_json::json!({"objectID": "recovered-delete"}),
                        OpLogOrigin::new(6000, "node-c").with_origin_seq(3),
                    ),
                ],
            )
            .unwrap();
        write_committed_seq(&tenant_path, 1).unwrap();
        let version_store = VersionStore::open(&tenant_path).unwrap();
        assert!(version_store
            .upsert(
                "already-committed",
                &VersionRecord::new(1000, "node-a", false, 1),
            )
            .unwrap());
        drop(version_store);
        drop(oplog);

        let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
        manager
            .recover_from_oplog(tenant_id, &index, &tenant_path)
            .unwrap();

        let recovered_store = VersionStore::open(&tenant_path).unwrap();
        assert_eq!(
            recovered_store.get("already-committed").unwrap(),
            Some(VersionRecord::new(1000, "node-a", false, 1))
        );
        assert_eq!(
            recovered_store.get("recovered-upsert").unwrap(),
            Some(VersionRecord {
                timestamp_ms: 5000,
                node_id: "node-b".to_string(),
                tombstone: false,
                oplog_seq: 2,
                origin_seq: Some(2),
                effect_digest: Some(crate::index::oplog::upsert_effect_digest(
                    &crate::types::Document::from_json(&serde_json::json!({
                        "objectID": "recovered-upsert",
                        "title": "Recovered"
                    }))
                    .unwrap(),
                )),
            })
        );
        assert_eq!(
            recovered_store.get("recovered-delete").unwrap(),
            Some(VersionRecord {
                timestamp_ms: 6000,
                node_id: "node-c".to_string(),
                tombstone: true,
                oplog_seq: 3,
                origin_seq: Some(3),
                effect_digest: Some(crate::index::oplog::delete_effect_digest(
                    "recovered-delete",
                )),
            })
        );
        assert_eq!(read_committed_seq(&tenant_path), 3);
        let retained = OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node")
            .unwrap()
            .read_since(0)
            .unwrap();
        assert_eq!(
            retained.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "recovery must not discard retained oplog evidence"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_document_recovery_fails_without_advancing_durable_state() {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "malformed_recovery";
        let tenant_path = temp_dir.path().join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let index = Arc::new(crate::index::Index::create(&tenant_path, schema).unwrap());
        IndexSettings::default()
            .save(tenant_path.join("settings.json"))
            .unwrap();
        let oplog = OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node").unwrap();
        oplog
            .append_operations_for_task(
                "malformed-task",
                vec![OpLogOperation::replicated(
                    "upsert",
                    serde_json::json!({"objectID": "missing-body"}),
                    OpLogOrigin::new(7000, "node-z"),
                )],
            )
            .unwrap();
        drop(oplog);

        let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
        let result = manager.recover_from_oplog(tenant_id, &index, &tenant_path);

        assert!(
            result.is_err(),
            "malformed document replay must fail closed"
        );
        assert_eq!(read_committed_seq(&tenant_path), 0);
        assert_eq!(
            VersionStore::open(&tenant_path)
                .unwrap()
                .get("missing-body")
                .unwrap(),
            None,
            "failed decoding must not publish version rows"
        );
        assert_eq!(
            index.reader().searcher().num_docs(),
            0,
            "failed decoding must not commit a partial Tantivy batch"
        );
        assert_eq!(
            OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node")
                .unwrap()
                .read_since(0)
                .unwrap()
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_committed_seq_refuses_recovery_without_mutating_state() {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "malformed_watermark";
        let tenant_path = temp_dir.path().join(tenant_id);
        std::fs::create_dir_all(&tenant_path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let index = Arc::new(crate::index::Index::create(&tenant_path, schema).unwrap());
        IndexSettings::default()
            .save(tenant_path.join("settings.json"))
            .unwrap();
        let oplog = OpLog::open(&tenant_path.join("oplog"), tenant_id, "local-node").unwrap();
        oplog
            .append_operations_for_task(
                "watermark-task",
                vec![OpLogOperation::replicated(
                    "upsert",
                    serde_json::json!({
                        "objectID": "must-not-replay",
                        "body": {"objectID": "must-not-replay", "title": "Uncommitted"}
                    }),
                    OpLogOrigin::new(7000, "node-z"),
                )],
            )
            .unwrap();
        std::fs::write(
            tenant_path.join(crate::index::oplog::COMMITTED_SEQ_FILE),
            "not-a-sequence",
        )
        .unwrap();
        drop(oplog);

        let manager = IndexManager::new_with_node_id(temp_dir.path(), "local-node");
        let error = manager
            .recover_from_oplog(tenant_id, &index, &tenant_path)
            .expect_err("corrupt watermark evidence must fail recovery closed");

        assert!(
            error.to_string().contains("not a u64"),
            "recovery error must identify malformed sequence evidence: {error}"
        );
        assert_eq!(index.reader().searcher().num_docs(), 0);
        assert_eq!(
            VersionStore::open(&tenant_path)
                .unwrap()
                .get("must-not-replay")
                .unwrap(),
            None
        );
        assert_eq!(
            std::fs::read_to_string(tenant_path.join(crate::index::oplog::COMMITTED_SEQ_FILE))
                .unwrap(),
            "not-a-sequence",
            "failed recovery must not replace corrupt watermark evidence"
        );
    }

    #[test]
    fn recovery_accepts_retained_leading_gap_before_replay() {
        let retained_tail = OpLogEntry {
            seq: 3,
            timestamp_ms: 2000,
            node_id: "node-a".to_string(),
            tenant_id: "retained-tail".to_string(),
            op_type: "clear".to_string(),
            payload: serde_json::json!({}),
        };

        IndexManager::validate_recovery_sequence("retained-tail", 1, &[retained_tail])
            .expect("retention may remove committed history before the first surviving tail entry");
    }

    #[test]
    fn recovery_rejects_gap_inside_retained_tail() {
        let retained_tail = [
            OpLogEntry {
                seq: 3,
                timestamp_ms: 2000,
                node_id: "node-a".to_string(),
                tenant_id: "internal-gap".to_string(),
                op_type: "clear".to_string(),
                payload: serde_json::json!({}),
            },
            OpLogEntry {
                seq: 5,
                timestamp_ms: 3000,
                node_id: "node-a".to_string(),
                tenant_id: "internal-gap".to_string(),
                op_type: "clear".to_string(),
                payload: serde_json::json!({}),
            },
        ];

        let error = IndexManager::validate_recovery_sequence("internal-gap", 1, &retained_tail)
            .unwrap_err();

        assert!(
            error.to_string().contains("expected seq 4, found 5"),
            "sequence failure must identify the exact missing local sequence: {error}"
        );
    }
    #[cfg(all(feature = "vector-search", feature = "s3-snapshots"))]
    #[tokio::test]
    async fn replacement_vector_tail_retains_best_effort_upsert_without_vectors() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("docs");
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let index = manager.get_or_load("docs").unwrap();
        let mut vectors =
            crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
        vectors.add("same", &[1., 0., 0.]).unwrap();
        vectors.add("untouched", &[0., 1., 0.]).unwrap();
        vectors.save(&path.join("vectors")).unwrap();
        let row = OpLogEntry {
            seq: 7,
            timestamp_ms: 7,
            node_id: "fixture".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: serde_json::json!({"objectID":"same","body":{"_id":"same","title":"writer retained the old vector after provider failure"}}),
        };
        let mut writer = index.writer().unwrap();
        crate::index::write_queue::ha_rows::apply_rows(
            crate::index::write_queue::ha_rows::ApplyRowsContext {
                manager: &manager,
                index: &index,
                writer: &mut writer,
                tenant: "docs",
                path: &path,
                settings: None,
                ha_context: None,
            },
            &[row],
            || Ok(()),
        )
        .unwrap();
        drop(writer);
        let rebuilt = manager.get_vector_index("docs").unwrap();
        assert_eq!(
            rebuilt.read().unwrap().get("same").unwrap(),
            Some(vec![1., 0., 0.])
        );
        assert_eq!(
            rebuilt.read().unwrap().get("untouched").unwrap(),
            Some(vec![0., 1., 0.])
        );
        manager.graceful_shutdown().await;
    }

    #[cfg(feature = "vector-search")]
    #[tokio::test]
    async fn slice4_a4_ordinary_vector_rebuild_ignores_clear_index_alias() {
        let root = tempfile::tempdir().unwrap();
        let tenant_path = root.path().join("docs");
        std::fs::create_dir(&tenant_path).unwrap();
        let manager = IndexManager::new(root.path());
        assert!(!manager.ha_recovery_enabled(&tenant_path));
        let rows = [
            OpLogEntry {
                seq: 1,
                timestamp_ms: 1,
                node_id: "fixture".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload: serde_json::json!({"objectID":"ordinary-vector","body":{"_id":"ordinary-vector","_vectors":{"default":[1.0,0.0,0.0]}}}),
            },
            OpLogEntry {
                seq: 2,
                timestamp_ms: 2,
                node_id: "fixture".into(),
                tenant_id: "docs".into(),
                op_type: "clear_index".into(),
                payload: serde_json::json!({"index_name":"docs"}),
            },
        ];
        // Ordinary staged-delta rebuild passes raw combined history here; its
        // existing clear semantics must not change with the new HA row alias.
        manager.rebuild_vector_index("docs", &tenant_path, &rows);
        let vectors = manager
            .get_vector_index("docs")
            .expect("ordinary vector reconstruction changed");
        assert_eq!(
            vectors.read().unwrap().get("ordinary-vector").unwrap(),
            Some(vec![1.0, 0.0, 0.0])
        );
        manager.graceful_shutdown().await;
    }
}

#[cfg(all(test, feature = "vector-search", feature = "s3-snapshots"))]
#[path = "recovery_ha_rows_tests.rs"]
mod ha_rows_tests;

#[cfg(test)]
#[path = "tag_writer_tests.rs"]
pub(super) mod tag_writer_tests;

#[cfg(all(test, feature = "s3-snapshots"))]
#[path = "recovery_sequence_tests.rs"]
mod sequence_tests;
