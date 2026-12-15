//! Private replacement catch-up; only the short final suffix needs admission.
use super::*;

const PREFIX_BYTES: usize = 4 * 1024 * 1024;

pub(super) const MAX_PREFIX_PASSES: usize = 3;

pub(super) struct PreparedReplacementPrefix {
    pub(super) log: OpLog,
    pub(super) versions: VersionStore,
    pub(super) through: u64,
    clear_stamps: crate::index::version_store::ReplacementClearStamps,
    index: Arc<Index>,
    writer: Option<crate::index::ManagedIndexWriter>,
    settings: Option<IndexSettings>,
    #[cfg(feature = "vector-search")]
    vectors: Option<crate::vector::index::VectorIndex>,
    #[cfg(feature = "vector-search")]
    vectors_modified: bool,
}

impl Drop for PreparedReplacementPrefix {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            if let Err(error) = writer.wait_merging_threads() {
                tracing::warn!(%error, "private replacement writer close failed");
            }
        }
    }
}

impl IndexManager {
    pub(super) async fn prepare_replacement_prefix_async(
        &self,
        source: &str,
        destination: &str,
        path: &Path,
        baseline: PublicationStagingBaseline,
    ) -> Result<PreparedReplacementPrefix> {
        self.replacement_prefix_worker(source, destination, path, baseline, None)
            .await
    }

    pub(super) async fn continue_replacement_prefix_async(
        &self,
        source: &str,
        destination: &str,
        path: &Path,
        baseline: PublicationStagingBaseline,
        prefix: PreparedReplacementPrefix,
    ) -> Result<PreparedReplacementPrefix> {
        self.replacement_prefix_worker(source, destination, path, baseline, Some(prefix))
            .await
    }

    async fn replacement_prefix_worker(
        &self,
        source: &str,
        destination: &str,
        path: &Path,
        baseline: PublicationStagingBaseline,
        prefix: Option<PreparedReplacementPrefix>,
    ) -> Result<PreparedReplacementPrefix> {
        let manager = self
            .self_weak
            .upgrade()
            .ok_or_else(|| invalid_publication("replacement manager was dropped"))?;
        let (source, destination_owned, path) =
            (source.to_owned(), destination.to_owned(), path.to_owned());
        let prefix = tokio::task::spawn_blocking(move || {
            let epoch = read_publication_epoch(
                &manager.base_path,
                &PublicationTarget::new(&destination_owned)?,
            )
            .map_err(|_| FlapjackError::ReplacementBaselineUnavailable)?;
            let (native, ceiling) = manager.validate_replacement_origin_at_watermark(
                &destination_owned,
                baseline,
                epoch,
                false,
            )?;
            let mut prefix = match prefix {
                Some(prefix) => prefix,
                None => manager.initialize_replacement_prefix(
                    &source,
                    &destination_owned,
                    &path,
                    baseline,
                    &native,
                    ceiling,
                )?,
            };
            if prefix.through > ceiling {
                return Err(FlapjackError::ReplacementDestinationChanged);
            }
            while prefix.through < ceiling {
                let mut rows = read_prefix_rows(&native, prefix.through)?;
                rows.retain(|entry| entry.seq <= ceiling);
                let last = rows
                    .last()
                    .ok_or(FlapjackError::ReplacementHistoryUnavailable)?
                    .seq;
                Self::require_contiguous_delta(&rows, prefix.through, last)?;
                let receipts = manager.replay_prepared_prefix_rows(
                    &source,
                    &destination_owned,
                    &path,
                    baseline.value(),
                    &mut prefix,
                    &rows,
                )?;
                prefix
                    .versions
                    .apply_replacement_prefix_receipts(
                        &manager.base_path.join(&destination_owned),
                        &receipts,
                        &mut prefix.clear_stamps,
                    )
                    .map_err(version_store_alignment_error)?;
            }
            manager.commit_prepared_prefix(&path, &mut prefix)?;
            write_committed_seq(&path, prefix.through)?;
            Ok::<_, FlapjackError>(prefix)
        })
        .await
        .map_err(|error| {
            FlapjackError::Io(format!("replacement prefix worker failed: {error}"))
        })??;
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(destination, "overlay-prefix-prepared");
        Ok(prefix)
    }

    fn initialize_replacement_prefix(
        &self,
        source: &str,
        destination: &str,
        path: &Path,
        baseline: PublicationStagingBaseline,
        native: &OpLog,
        ceiling: u64,
    ) -> Result<PreparedReplacementPrefix> {
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(destination, "overlay-replay-window");
        let destination_path = self.base_path.join(destination);
        if path == destination_path {
            return Err(invalid_publication("replacement prefix must be private"));
        }
        Self::resolve_legacy_version_proofs(path)?;
        let versions = VersionStore::open(path).map_err(version_store_alignment_error)?;
        let old = VersionStore::open(&destination_path).map_err(version_store_alignment_error)?;
        let cut = if baseline.value() > 0 {
            let row = native
                .read_retained_row(baseline.value())?
                .ok_or(FlapjackError::ReplacementHistoryUnavailable)?;
            Some(crate::index::oplog::OpLogReceipt {
                seq: row.seq,
                object_id: None,
                timestamp_ms: row.timestamp_ms,
                node_id: row.node_id,
                is_tombstone: true,
                origin_seq: crate::index::oplog::replication_origin_seq(&row.payload)?,
                effect_digest: None,
            })
        } else {
            None
        };
        // Untouched staged proofs belong to the opening cut, not to a later
        // preparation ceiling. Destination-only records are removed at that cut.
        versions
            .merge_replacement_evidence(&old, ceiling, cut.as_ref())
            .map_err(version_store_alignment_error)?;
        drop(old);
        if self.base_path.join(source) == path {
            self.oplogs.remove(source);
        }
        let log_path = path.join(OPLOG_DIR);
        if log_path.exists() {
            std::fs::remove_dir_all(&log_path)?;
        }
        write_committed_seq(path, 0)?;
        let log = OpLog::open(&log_path, destination, "local")?;
        let start = native
            .first_replacement_sequence()?
            .unwrap_or(1)
            .saturating_sub(1);
        if start > baseline.value() {
            return Err(FlapjackError::ReplacementHistoryUnavailable);
        }
        log.advance_current_seq_floor(start);
        let index = self.open_tenant_index_without_write_queue(path)?;
        let settings = self.load_settings_after_config(source, path)?;
        let writer = index.writer()?;
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        Ok(PreparedReplacementPrefix {
            log,
            versions,
            through: start,
            clear_stamps: crate::index::version_store::ReplacementClearStamps::at_cut(cut.as_ref()),
            index,
            writer: Some(writer),
            settings,
            #[cfg(feature = "vector-search")]
            vectors: Self::read_vector_index(source, path),
            #[cfg(feature = "vector-search")]
            vectors_modified: false,
        })
    }

    fn replay_prepared_prefix_rows(
        &self,
        source: &str,
        destination: &str,
        path: &Path,
        after: u64,
        prefix: &mut PreparedReplacementPrefix,
        rows: &[OpLogEntry],
    ) -> Result<Vec<crate::index::oplog::OpLogReceipt>> {
        let last = rows.last().map_or(prefix.through, |entry| entry.seq);
        let ops = rows
            .iter()
            .filter(|entry| {
                entry.seq > after
                    && (Self::is_document_recovery_op(&entry.op_type)
                        || entry.op_type == "clear_index")
            })
            .cloned()
            .collect::<Vec<_>>();
        let receipts = self.replay_replacement_prefix_batch(
            RecoveryDocumentContext {
                tenant_id: destination,
                index: &prefix.index,
                tenant_path: path,
                settings: prefix.settings.as_ref(),
                seq_window: RecoverySeqWindow {
                    committed_seq: prefix.through,
                    final_seq: last,
                    #[cfg(feature = "s3-snapshots")]
                    row_count: rows.len(),
                },
            },
            prefix
                .writer
                .as_mut()
                .expect("private writer closes only at publication"),
            &ops,
            &self.base_path.join(destination),
        )?;
        #[cfg(feature = "vector-search")]
        for entry in &ops {
            prefix.vectors_modified |=
                Self::apply_replacement_vector_effect(source, entry, &mut prefix.vectors);
        }
        #[cfg(not(feature = "vector-search"))]
        let _ = source;
        prefix.log.append_replacement_prefix(rows)?;
        prefix.through = last;
        Ok(receipts)
    }

    fn commit_prepared_prefix(
        &self,
        path: &Path,
        prefix: &mut PreparedReplacementPrefix,
    ) -> Result<()> {
        #[cfg(not(feature = "vector-search"))]
        let _ = path;
        prefix
            .writer
            .as_mut()
            .expect("private writer closes only at publication")
            .commit()?;
        #[cfg(feature = "vector-search")]
        if prefix.vectors_modified {
            // Keep the in-memory vector owner across passes. Persistence remains
            // whole-index work, measured separately by the fence-bound follow-up.
            if let Some(vectors) = &prefix.vectors {
                Self::save_rebuilt_vector_index(path, vectors)?;
            }
            prefix.vectors_modified = false;
        }
        Ok(())
    }

    #[cfg(feature = "vector-search")]
    pub(super) fn apply_replacement_vector_effect(
        source: &str,
        entry: &OpLogEntry,
        vectors: &mut Option<crate::vector::index::VectorIndex>,
    ) -> bool {
        if entry.op_type == "clear_index" {
            let mut clear = entry.clone();
            clear.op_type = "clear".into();
            return Self::apply_vector_recovery_entry(source, &clear, vectors, false);
        }
        let mut modified = false;
        if entry.op_type == "upsert" {
            let mut delete = entry.clone();
            delete.op_type = "delete".into();
            delete.payload = serde_json::json!({"objectID":Self::recovery_object_id(entry)});
            modified |= Self::apply_vector_recovery_entry(source, &delete, vectors, false);
        }
        modified | Self::apply_vector_recovery_entry(source, entry, vectors, false)
    }

    pub(super) fn replacement_prefix_tail(
        &self,
        destination: &str,
        baseline: PublicationStagingBaseline,
        epoch: publication::PublicationEpoch,
        prefix: &PreparedReplacementPrefix,
        drained: bool,
    ) -> Result<Option<(Vec<OpLogEntry>, u64)>> {
        let (native, watermark) =
            self.validate_replacement_origin_at_watermark(destination, baseline, epoch, drained)?;
        if prefix.through > watermark {
            return Err(FlapjackError::ReplacementDestinationChanged);
        }
        let mut tail = read_prefix_rows(&native, prefix.through)?;
        tail.retain(|entry| entry.seq <= watermark);
        let last = tail.last().map_or(prefix.through, |entry| entry.seq);
        if last < watermark
            || tail
                .iter()
                .any(|entry| matches!(entry.op_type.as_str(), "clear" | "clear_index"))
        {
            // Large tails and clears do their work on the next private pass,
            // with writes open. In particular a clear never scans version keys
            // under final admission.
            return Ok(None);
        }
        Self::require_contiguous_delta(&tail, prefix.through, watermark)?;
        Ok(Some((tail, watermark)))
    }

    pub(super) fn finish_replacement_prefix(
        &self,
        source: &str,
        destination: &str,
        path: &Path,
        mut prefix: PreparedReplacementPrefix,
        tail: &[OpLogEntry],
        watermark: u64,
    ) -> Result<()> {
        let receipts = self.replay_prepared_prefix_rows(
            source,
            destination,
            path,
            prefix.through,
            &mut prefix,
            tail,
        )?;
        self.commit_prepared_prefix(path, &mut prefix)?;
        prefix
            .writer
            .take()
            .expect("private writer closes only at publication")
            .wait_merging_threads()?;
        prefix
            .versions
            .finish_replacement_evidence(
                &self.base_path.join(destination),
                watermark,
                &receipts,
                &mut prefix.clear_stamps,
            )
            .map_err(version_store_alignment_error)?;
        write_committed_seq(path, watermark)?;
        if prefix.log.current_seq() != watermark || read_strict_committed_seq(path)? != watermark {
            return Err(invalid_publication(
                "private replacement prefix watermark mismatch",
            ));
        }
        if watermark > 0 && prefix.log.read_retained_row(watermark)?.is_none() {
            return Err(FlapjackError::ReplacementHistoryUnavailable);
        }
        drop(prefix);
        Ok(())
    }
}

fn read_prefix_rows(native: &OpLog, through: u64) -> Result<Vec<OpLogEntry>> {
    native
        .read_committed_bounded(through, PREFIX_BYTES)
        .map_err(|error| match error {
            FlapjackError::Json(_) => FlapjackError::ReplacementHistoryUnavailable,
            FlapjackError::Io(message)
                if message == "HA oplog sequence gap" || message == "HA committed rows missing" =>
            {
                FlapjackError::ReplacementHistoryUnavailable
            }
            other => other,
        })
}
