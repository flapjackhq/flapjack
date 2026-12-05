//! HA append fencing and the upload frontier; no early acknowledgement path.
use super::*;

pub(crate) struct AppendedTaskGroup {
    pub receipts: Vec<Vec<OpLogReceipt>>,
    pub rows: Vec<OpLogEntry>,
}

impl OpLog {
    /// Bind an existing handle when its namespace is registered as HA. New
    /// handles also infer this mode from the startup flag and durable journal.
    pub(crate) fn enable_ha_append_checks(&self) -> crate::error::Result<()> {
        if self.ha_append_checks_enabled() {
            return Ok(());
        }
        self.raise_ha_upload_ceiling(self.committed_seq()?.unwrap_or(0))?;
        self.ha_append_checks.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn ha_append_checks_enabled(&self) -> bool {
        self.ha_append_checks.load(Ordering::Acquire)
    }

    pub(crate) fn ha_upload_ceiling(&self) -> u64 {
        self.ha_upload_ceiling.load(Ordering::Acquire)
    }

    pub(crate) fn raise_ha_upload_ceiling(&self, through: u64) -> crate::error::Result<()> {
        let current = self.current_seq();
        if through > current || self.ha_upload_ceiling() > current {
            self.recovery_required.store(true, Ordering::Release);
            return Err(crate::FlapjackError::Io(format!(
                "HA upload ceiling cannot exceed oplog tail {current} (requested={through})"
            )));
        }
        self.ha_upload_ceiling.fetch_max(through, Ordering::AcqRel);
        Ok(())
    }

    pub(super) fn check_applied_span(
        &self,
        previous: u64,
        requested: u64,
        applied: impl IntoIterator<Item = u64>,
    ) -> crate::error::Result<()> {
        if requested <= previous {
            return Ok(()); // Idempotent certification does not advance the mark.
        }
        let mut through = previous;
        for sequence in applied {
            if sequence <= previous && through == previous {
                continue;
            }
            if through.checked_add(1) != Some(sequence) {
                self.recovery_required.store(true, Ordering::Release);
                return Err(crate::FlapjackError::Io(format!(
                    "HA committed sequence gap after {through}: found {sequence}"
                )));
            }
            through = sequence;
        }
        if through != requested {
            self.recovery_required.store(true, Ordering::Release);
            return Err(crate::FlapjackError::Io(format!(
                "HA applied range ends at {through}, requested committed sequence {requested}"
            )));
        }
        Ok(())
    }

    /// Append several tasks under one segment lock and one data fsync. Task
    /// boundaries are preserved in the returned receipt groups and row tags.
    /// Rotation happens only after every group's row is durable, so a torn
    /// group remains in the active segment for the existing startup repair.
    pub fn append_task_group(
        &self,
        tasks: Vec<(String, Vec<OpLogOperation>)>,
    ) -> crate::error::Result<Vec<Vec<OpLogReceipt>>> {
        self.append_task_group_inner::<false>(tasks)
            .map(|group| group.receipts)
    }

    /// Move the exact serialized rows to APPLY only after the whole group is durable.
    /// No retained history is read and no payload is cloned.
    pub(crate) fn append_task_group_with_rows(
        &self,
        tasks: Vec<(String, Vec<OpLogOperation>)>,
    ) -> crate::error::Result<AppendedTaskGroup> {
        self.append_task_group_inner::<true>(tasks)
    }

    fn append_task_group_inner<const CAPTURE_ROWS: bool>(
        &self,
        tasks: Vec<(String, Vec<OpLogOperation>)>,
    ) -> crate::error::Result<AppendedTaskGroup> {
        #[cfg(test)]
        run_after_batch_sequence_snapshot_hook_for_test(self);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut segment = self.segment.lock().unwrap();
        self.check_append_allowed(&segment)?;
        let mut groups = Vec::with_capacity(tasks.len());
        let mut rows = Vec::new();
        let mut through = self.current_seq();
        let initial = through;
        let size_before = segment.size;
        for (task, operations) in tasks {
            let result = self.append_entries_locked::<CAPTURE_ROWS>(
                &mut segment,
                Some(&task),
                operations,
                now,
                AppendDurability::Buffered,
                through,
            );
            match result {
                Ok(mut appended) => {
                    groups.push(appended.receipts);
                    rows.append(&mut appended.rows);
                    through = appended.last_seq;
                }
                Err(error) => return self.finish_failed_append(&mut segment, None, error),
            }
        }
        if through == initial {
            return Ok(AppendedTaskGroup {
                receipts: groups,
                rows,
            });
        }
        if let Err(error) = self.sync_row_segment(&segment) {
            return self.finish_failed_append(&mut segment, None, error);
        }
        self.record_segment_maximum(&segment, size_before, through);
        self.current_seq.store(through, Ordering::SeqCst);
        if segment.size >= self.segment_max_bytes.load(Ordering::Relaxed) {
            if let Err(error) = self.rotate_segment_locked(&mut segment) {
                return self.finish_failed_append(&mut segment, None, error);
            }
        }
        // NUMBERING may raise the durable row ceiling. Upload also requires
        // committed_read_ceiling's separately published committed watermark.
        Ok(AppendedTaskGroup {
            receipts: groups,
            rows,
        })
    }
}

impl OpLog {
    pub(crate) fn bind_ha_pipeline(&self, context: crate::index::ha_log::HaIndexContext) {
        *self.ha_pipeline.lock().unwrap() = Some(context);
    }

    pub(crate) fn ha_pipeline_context(&self) -> Option<crate::index::ha_log::HaIndexContext> {
        self.ha_index_context()
            .filter(|context| context.config().pipeline_enabled())
    }

    /// Captured registration owner for either HA worker implementation.
    pub(crate) fn ha_index_context(&self) -> Option<crate::index::ha_log::HaIndexContext> {
        self.ha_pipeline.lock().unwrap().clone()
    }
}
