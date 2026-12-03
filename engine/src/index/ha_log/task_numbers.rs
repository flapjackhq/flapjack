//! Client task evidence is carried by whole, consecutive row frames.
use super::*;

const FIELD: &str = "_flapjack_ha_task";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFrame {
    pub number: i64,
    pub ordinal: usize,
    pub total: usize,
    pub eligible: bool,
}

impl TaskFrame {
    pub fn read(payload: &serde_json::Value) -> Result<Option<Self>> {
        let Some(value) = payload.get(FIELD) else {
            return Ok(None);
        };
        let frame: Self = serde_json::from_value(value.clone())?;
        if frame.number <= 0
            || frame.number == i64::MAX
            || frame.total == 0
            || frame.ordinal >= frame.total
        {
            return Err(invalid("invalid client task frame"));
        }
        Ok(Some(frame))
    }

    pub fn insert(&self, payload: &mut serde_json::Value) -> Result<()> {
        payload
            .as_object_mut()
            .ok_or_else(|| invalid("task row payload is not an object"))?
            .insert(FIELD.into(), serde_json::to_value(self)?);
        Ok(())
    }
}

/// At most one unfinished frame: one admitted task's rows are contiguous.
/// A restart can discard this progress, as it discards the in-memory task map.
#[derive(Default)]
pub(super) struct ReplayProgress(Option<Progress>);

struct Progress {
    number: i64,
    total: usize,
    seen: usize,
    sequence: u64,
    eligible: bool,
}

impl ReplayProgress {
    pub(super) fn apply(&mut self, entries: &[OpLogEntry]) -> Result<Vec<(i64, u64)>> {
        let mut completed = Vec::new();
        for entry in entries {
            let Some(frame) = TaskFrame::read(&entry.payload)? else {
                self.0 = None;
                continue;
            };
            if frame.ordinal == 0 {
                self.0 = Some(Progress {
                    number: frame.number,
                    total: frame.total,
                    seen: 0,
                    sequence: entry.seq.saturating_sub(1),
                    eligible: frame.eligible,
                });
            }
            let Some(progress) = self.0.as_mut() else {
                continue;
            };
            if progress.number != frame.number
                || progress.total != frame.total
                || progress.seen != frame.ordinal
                || progress.sequence.checked_add(1) != Some(entry.seq)
                || progress.eligible != frame.eligible
            {
                self.0 = None;
                continue;
            }
            progress.seen += 1;
            progress.sequence = entry.seq;
            if progress.seen == progress.total {
                if progress.eligible {
                    completed.push((progress.number, entry.seq));
                }
                self.0 = None;
            }
        }
        Ok(completed)
    }
}

pub(crate) fn max_number(entries: &[OpLogEntry]) -> Result<i64> {
    entries.iter().try_fold(0, |max, entry| {
        Ok(max.max(TaskFrame::read(&entry.payload)?.map_or(0, |frame| frame.number)))
    })
}

pub(super) fn publish_replayed(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    entries: &[OpLogEntry],
) -> Result<()> {
    let completed = upload.task_progress.lock().unwrap().apply(entries)?;
    for (number, sequence) in completed {
        manager.register_ha_replayed_task(tenant, number, sequence, upload.generation);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(seq: u64, ordinal: usize, total: usize) -> OpLogEntry {
        let mut payload = serde_json::json!({"objectID":seq.to_string()});
        TaskFrame {
            number: 900,
            ordinal,
            total,
            eligible: true,
        }
        .insert(&mut payload)
        .unwrap();
        OpLogEntry {
            seq,
            timestamp_ms: 1,
            node_id: "writer".into(),
            tenant_id: "docs".into(),
            op_type: "delete".into(),
            payload,
        }
    }

    #[test]
    fn split_task_publishes_only_after_its_final_consecutive_row() {
        let mut progress = ReplayProgress::default();
        assert!(progress
            .apply(&[row(1, 0, 3), row(2, 1, 3)])
            .unwrap()
            .is_empty());
        assert_eq!(progress.apply(&[row(3, 2, 3)]).unwrap(), vec![(900, 3)]);
    }

    #[test]
    fn lost_prefix_gap_and_rejected_frame_never_publish() {
        let mut progress = ReplayProgress::default();
        assert!(progress.apply(&[row(2, 1, 2)]).unwrap().is_empty());
        assert!(progress
            .apply(&[row(3, 0, 2), row(5, 1, 2)])
            .unwrap()
            .is_empty());
        let mut rejected = row(6, 0, 1);
        rejected.payload[FIELD]["eligible"] = serde_json::json!(false);
        assert!(progress.apply(&[rejected]).unwrap().is_empty());
        assert_eq!(max_number(&[row(8, 0, 1)]).unwrap(), 900);
    }
}
