//! Client task evidence is carried by whole, consecutive row frames.
use super::*;
#[path = "retry_results.rs"]
pub mod retry_results;

const FIELD: &str = "_flapjack_ha_task";

#[cfg(test)]
type ReadHandoff = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
#[cfg(test)]
static READ_AFTER_SQL: once_cell::sync::Lazy<dashmap::DashMap<PathBuf, ReadHandoff>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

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

/// A successful public no-effect task still needs a replayable certificate.
/// Internal settle bypasses record preparation and keeps its zero-row protocol.
pub(crate) fn frame_client_operations(
    rows: &mut Vec<crate::index::oplog::OpLogOperation>,
    number: i64,
    eligible: bool,
) -> Result<()> {
    if rows.is_empty() && eligible {
        rows.push(crate::index::oplog::OpLogOperation::local(
            "task_complete",
            serde_json::json!({}),
        ));
    }
    let total = rows.len();
    for (ordinal, row) in rows.iter_mut().enumerate() {
        TaskFrame {
            number,
            ordinal,
            total,
            eligible,
        }
        .insert(&mut row.payload)?;
    }
    Ok(())
}

/// A no-effect marker is one certified row and zero received documents.
/// Its publisher records the same exact sequence in both existing fields;
/// internal issuer-only barriers still have an empty sequence certificate.
pub(super) fn expected_rows(task: &crate::types::TaskInfo) -> usize {
    if task.received_documents == 0
        && task.committed_oplog_seqs.as_deref().is_some_and(|rows| {
            rows.len() == 1 && rows[0] > 0 && task.ha_noop_source_seq == Some(rows[0])
        })
    {
        1
    } else {
        task.received_documents
    }
}

/// At most one unfinished frame: one admitted task's rows are contiguous.
/// Recovery can seed it from the checkpoint's validated, expiring frame proof.
#[derive(Clone, Default)]
pub(super) struct ReplayProgress {
    frame: Option<Progress>,
    expires: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Progress {
    number: i64,
    total: usize,
    seen: usize,
    sequence: u64,
    eligible: bool,
}

impl ReplayProgress {
    fn resume(prefix: FramePrefix) -> Self {
        Self {
            frame: Some(prefix.frame),
            expires: Some(prefix.expires),
        }
    }

    fn forget(&mut self) {
        self.frame = None;
        self.expires = None;
    }

    fn expire(&mut self) {
        if self
            .expires
            .is_some_and(|end| end <= retry_results::now_ms())
        {
            self.forget();
        }
    }

    fn covers(&self, sequence: u64) -> bool {
        self.expires.is_some()
            && self
                .frame
                .as_ref()
                .is_some_and(|frame| sequence <= frame.sequence)
    }

    pub(super) fn apply(&mut self, entries: &[OpLogEntry]) -> Result<Vec<(i64, u64)>> {
        self.apply_payloads(entries.iter().map(|entry| (entry.seq, &entry.payload)))
    }

    fn apply_payloads<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (u64, &'a serde_json::Value)>,
    ) -> Result<Vec<(i64, u64)>> {
        let mut completed = Vec::new();
        for (sequence, payload) in entries {
            self.expire();
            // A saved remote cursor can lag the native checkpoint. Replaying
            // already covered objects must not discard its valid frame proof.
            if self.covers(sequence) {
                continue;
            }
            let Some(frame) = TaskFrame::read(payload)? else {
                self.forget();
                continue;
            };
            if frame.ordinal == 0 {
                self.expires = None;
                self.frame = Some(Progress {
                    number: frame.number,
                    total: frame.total,
                    seen: 0,
                    sequence: sequence.saturating_sub(1),
                    eligible: frame.eligible,
                });
            }
            let Some(progress) = self.frame.as_mut() else {
                continue;
            };
            if !progress.advance(&frame, sequence) {
                self.forget();
                continue;
            }
            if progress.seen == progress.total {
                if progress.eligible {
                    completed.push((progress.number, sequence));
                }
                self.forget();
            }
        }
        Ok(completed)
    }
}

impl Progress {
    fn advance(&mut self, frame: &TaskFrame, sequence: u64) -> bool {
        if self.number != frame.number
            || self.total != frame.total
            || self.seen != frame.ordinal
            || self.sequence.checked_add(1) != Some(sequence)
            || self.eligible != frame.eligible
        {
            return false;
        }
        self.seen += 1;
        self.sequence = sequence;
        true
    }
}

/// One unfinished eligible frame, frozen at a checkpoint's exact prefix.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FramePrefix {
    index: String,
    frame: Progress,
    started: u64,
    expires: u64,
}
impl FramePrefix {
    pub(super) fn valid_at(&self, path: &Path, through: u64) -> bool {
        crate::validate_index_name(&self.index).is_ok()
            && path.ends_with(&self.index)
            && self.frame.number > 0
            && self.frame.number < i64::MAX
            && self.frame.eligible
            && self.frame.seen > 0
            && self.frame.seen < self.frame.total
            && self.frame.sequence == through
            && through >= self.frame.seen as u64
            && self.started > 0
            && self.expires > self.started
            && self.expires - self.started <= retry_results::RETENTION_MS
    }
    pub(super) fn cost(&self) -> usize {
        256 + 4 * self.index.len()
    }
    pub(super) fn live(&self) -> bool {
        self.expires > retry_results::now_ms()
    }
    pub(super) fn observe(slot: &mut Option<Self>, row: &OpLogEntry) -> Result<Option<i64>> {
        let Some(frame) = TaskFrame::read(&row.payload)?.filter(|frame| frame.eligible) else {
            *slot = None;
            return Ok(None);
        };
        if frame.ordinal == 0 {
            let started = row.timestamp_ms.min(retry_results::now_ms());
            *slot = Some(Self {
                index: row.tenant_id.clone(),
                frame: Progress {
                    number: frame.number,
                    total: frame.total,
                    seen: 0,
                    sequence: row.seq.saturating_sub(1),
                    eligible: frame.eligible,
                },
                started,
                expires: started.saturating_add(retry_results::RETENTION_MS),
            });
        }
        let Some(prefix) = slot.as_mut() else {
            return Ok(None);
        };
        if !prefix.live() || prefix.index != row.tenant_id || !prefix.frame.advance(&frame, row.seq)
        {
            *slot = None;
            return Ok(None);
        }
        if prefix.frame.seen == prefix.frame.total {
            *slot = None;
            return Ok(Some(frame.number));
        }
        Ok(None)
    }
}

/// Certify a final row against the durable frame prefix, including after a
/// restart between replay groups. No process-local APPLY cursor owns history.
pub(crate) fn applied_client_rows<'a>(
    oplog: Option<&crate::index::oplog::OpLog>,
    entries: impl IntoIterator<Item = (u64, &'a serde_json::Value)>,
) -> Result<Vec<crate::index::version_store::ClientTaskRow>> {
    let entries: Vec<_> = entries.into_iter().collect();
    let mut recovered = None;
    let mut completed = Vec::new();
    for &(sequence, payload) in &entries {
        let Some(frame) = TaskFrame::read(payload)? else {
            continue;
        };
        if !frame.eligible || frame.ordinal != frame.total - 1 {
            continue;
        }
        let Some(first_seq) = sequence
            .checked_sub(frame.ordinal as u64)
            .filter(|seq| *seq > 0)
        else {
            continue;
        };
        let first = first_task_frame(oplog, &entries, first_seq)?;
        if first
            != Some(TaskFrame {
                ordinal: 0,
                ..frame.clone()
            })
        {
            // A retained contradictory first row cannot be overridden by a cache.
            if first.is_some() || !retry_results_enabled() {
                continue;
            }
            if recovered.is_none() {
                recovered = Some(replayed_completions(oplog, &entries)?);
            }
            if !recovered
                .as_ref()
                .unwrap()
                .contains(&(frame.number, sequence))
            {
                continue;
            }
        }
        i64::try_from(sequence)
            .map_err(|_| invalid("client task sequence exceeds its store representation"))?;
        completed.push(crate::index::version_store::ClientTaskRow {
            number: frame.number,
            last_seq: sequence,
        });
    }
    Ok(completed)
}

fn first_task_frame(
    oplog: Option<&crate::index::oplog::OpLog>,
    entries: &[(u64, &serde_json::Value)],
    first_seq: u64,
) -> Result<Option<TaskFrame>> {
    let local = entries
        .first()
        .and_then(|(start, _)| first_seq.checked_sub(*start))
        .and_then(|offset| usize::try_from(offset).ok())
        .and_then(|offset| entries.get(offset))
        .filter(|(seq, _)| *seq == first_seq);
    if let Some((_, payload)) = local {
        TaskFrame::read(payload)
    } else if let Some(oplog) = oplog {
        oplog
            .read_retained_row(first_seq)?
            .map(|row| TaskFrame::read(&row.payload))
            .transpose()
            .map(Option::flatten)
    } else {
        Ok(None)
    }
}

fn replayed_completions(
    oplog: Option<&crate::index::oplog::OpLog>,
    entries: &[(u64, &serde_json::Value)],
) -> Result<std::collections::BTreeSet<(i64, u64)>> {
    let Some(context) = oplog.and_then(|log| log.ha_index_context()) else {
        return Ok(Default::default());
    };
    // Startup owns the only disk read. Native certification clones bounded
    // per-index progress without filesystem IO or changing replay's cursor.
    let mut progress = context.upload.task_progress.lock().unwrap().clone();
    Ok(progress
        .apply_payloads(entries.iter().copied())?
        .into_iter()
        .collect())
}

/// Persist evidence before the native owner advances its applied watermark.
/// The table row alone never certifies publication: both frontiers must cover it.
pub(crate) fn record_applied_tasks(
    oplog: Option<&crate::index::oplog::OpLog>,
    path: &Path,
    rows: &[OpLogEntry],
) -> Result<()> {
    let tasks = applied_client_rows(oplog, rows.iter().map(|row| (row.seq, &row.payload)))?;
    crate::index::version_store::VersionStore::record_client_tasks(path, &tasks)?;
    Ok(())
}

/// Bound each read while keeping the durable recovery certificate on a task
/// boundary. A single large task may exceed the usual group byte target.
pub(crate) fn recovery_window(
    oplog: &crate::index::oplog::OpLog,
    after: u64,
) -> Result<Vec<OpLogEntry>> {
    let mut entries = oplog.read_recovery_bounded(after, MAX_ENTRIES_BYTES)?;
    let Some(last) = entries.last() else {
        return Ok(entries);
    };
    let Some(frame) = TaskFrame::read(&last.payload)? else {
        return Ok(entries);
    };
    let mut ordinal = frame.ordinal + 1;
    while ordinal < frame.total {
        let through = entries.last().unwrap().seq;
        let suffix = oplog.read_recovery_bounded(through, MAX_ENTRIES_BYTES)?;
        if suffix.is_empty() {
            // A torn, unacknowledged final append can contain only a prefix.
            // Apply its durable rows; it can never complete a client frame.
            break;
        }
        for entry in suffix {
            let Some(next) = TaskFrame::read(&entry.payload)? else {
                return Ok(entries);
            };
            if next.number != frame.number
                || next.total != frame.total
                || next.eligible != frame.eligible
                || next.ordinal != ordinal
            {
                // P may be a torn, never-acknowledged append followed by G.
                // Leave G for the next recovery window; P cannot be certified.
                return Ok(entries);
            }
            entries.push(entry);
            ordinal += 1;
            if ordinal == frame.total {
                // Do not extend into another task returned by the bounded read.
                break;
            }
        }
    }
    Ok(entries)
}

pub(crate) fn max_number(entries: &[OpLogEntry]) -> Result<i64> {
    entries.iter().try_fold(0, |max, entry| {
        Ok(max.max(TaskFrame::read(&entry.payload)?.map_or(0, |frame| frame.number)))
    })
}

fn retry_results_enabled() -> bool {
    std::env::var("FLAPJACK_HA_RETRY_RESULTS").as_deref() == Ok("1")
}

fn recovery_prefix(oplog: &crate::index::oplog::OpLog, path: &Path) -> Result<Option<FramePrefix>> {
    // OFF uses the base's opening bound even when protected history remains.
    // Retirement owns that history; task reconstruction must not open it.
    if !retry_results_enabled() {
        return Ok(None);
    }
    retry_results::stored_frame(oplog, path).map(|prefix| prefix.filter(FramePrefix::live))
}

/// Rebuild complete eligible tasks using the same frozen unfinished-frame proof.
/// SQLite already owns completed tasks at/below that checkpoint; retain its
/// unfinished progress for the remote catch-up which follows registration.
pub(super) fn register_recovered(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    after: u64,
) -> Result<u64> {
    let Some(oplog) = manager.get_existing_oplog(tenant)? else {
        return Ok(0);
    };
    let committed = oplog.committed_seq()?.unwrap_or(0);
    if after > committed {
        return Err(invalid(
            "HA recovery task bound is above the applied prefix",
        ));
    }
    let path = manager.base_path.join(tenant);
    let prefix = recovery_prefix(&oplog, &path)?;
    let seed = prefix.as_ref().map(|prefix| prefix.frame.number);
    let mut through = prefix
        .as_ref()
        .map_or(after, |prefix| prefix.frame.sequence);
    let mut progress = prefix.map(ReplayProgress::resume).unwrap_or_default();
    if let Some(number) = seed {
        manager.raise_ha_task_floor(number)?;
    }
    while through < committed {
        let entries = oplog.read_committed_bounded(through, MAX_ENTRIES_BYTES)?;
        let last = entries
            .last()
            .ok_or_else(|| invalid("HA recovered task prefix is missing"))?
            .seq;
        if last > committed {
            return Err(invalid(
                "HA applied prefix changed during task registration",
            ));
        }
        manager.raise_ha_task_floor(max_number(&entries)?)?;
        for (number, sequence) in progress.apply(&entries)? {
            if seed == Some(number) {
                i64::try_from(sequence).map_err(|_| {
                    invalid("client task sequence exceeds its store representation")
                })?;
                // Local recovery can precede HA registration. Repair that one
                // now-durable certificate, not only its process-local task map.
                crate::index::version_store::VersionStore::record_client_tasks(
                    &path,
                    &[crate::index::version_store::ClientTaskRow {
                        number,
                        last_seq: sequence,
                    }],
                )?;
            }
            manager.register_ha_replayed_task(tenant, number, sequence, upload.generation);
        }
        through = last;
    }
    // Base discarded registration-local progress. Only protected recovery may
    // seed the later remote suffix or native certificate fallback from it.
    if retry_results_enabled() {
        *upload.task_progress.lock().unwrap() = progress;
    }
    Ok(committed)
}

/// An HA engine's answer for a client task memory does not hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaTaskRead {
    /// A row covered by both native APPLY and remote confirmation.
    Published(u64),
    /// Not known yet, or this engine cannot say: the client polls again.
    NotPublished,
    /// This admitted writer just checked the log end, but has no retained
    /// complete task certificate for this number.
    Unknown,
}

/// A live recovered answer repairs exactly one existing bounded task row.
/// Called in the HTTP owner's blocking pool; the publication pin covers IO.
pub fn repair_retry_task(
    manager: &IndexManager,
    context: &HaIndexContext,
    number: i64,
    sequence: u64,
) -> Result<()> {
    if !retry_results_enabled() {
        return Ok(());
    }
    let log = manager.ha_log().ok_or(FlapjackError::WriteAckTimeout)?;
    let _pin = context.pin(manager, log)?;
    if number <= 0 || !retry_results::published(log, context, sequence) {
        return Err(FlapjackError::WriteAckTimeout);
    }
    let resident = manager
        .ha_client_task(Some(&context.registration().tenant_id), &number.to_string())
        .is_ok_and(|task| task.ha_registration_generation == Some(context.generation()));
    let path = manager.base_path.join(&context.registration().tenant_id);
    if resident
        && crate::index::version_store::VersionStore::read_client_task(&path, number)
            == crate::index::version_store::ClientTaskRead::Published(sequence)
    {
        return Ok(());
    }
    crate::index::version_store::VersionStore::record_client_tasks(
        &path,
        &[crate::index::version_store::ClientTaskRow {
            number,
            last_seq: sequence,
        }],
    )?;
    if crate::index::version_store::VersionStore::read_client_task(&path, number)
        != crate::index::version_store::ClientTaskRead::Published(sequence)
    {
        crate::index::version_store::VersionStore::record_client_tasks(
            &path,
            &[crate::index::version_store::ClientTaskRow {
                number,
                last_seq: sequence,
            }],
        )?;
    }
    if resident {
        return context.check_current(log);
    }
    manager.register_ha_replayed_task(
        &context.registration().tenant_id,
        number,
        sequence,
        context.generation(),
    );
    context.check_current(log)
}

/// How long the log-end check of a no-row read may take before it answers
/// `notPublished` (the stock client polls again after about 200 ms).
const UNKNOWN_PROBE_BUDGET: Duration = Duration::from_millis(500);

impl HaLog {
    /// The task read for an id memory does not hold. A row counts only when
    /// both native APPLY and remote confirmation cover it in this registration.
    /// No row reads
    /// 404 only on the admitted writer, after a forced log-end probe with
    /// admission still passing; anything else reads `notPublished`.
    pub async fn client_task_after_restart(
        &self,
        manager: &IndexManager,
        tenant: &str,
        id: &str,
    ) -> HaTaskRead {
        let Ok(number) = id.parse::<i64>() else {
            return HaTaskRead::Unknown;
        };
        let Some(context) = self.index_context(tenant) else {
            return HaTaskRead::NotPublished;
        };
        let path = manager.base_path.join(tenant);
        let read = tokio::task::spawn_blocking(move || {
            crate::index::version_store::VersionStore::read_client_task(&path, number)
        })
        .await
        .unwrap_or(crate::index::version_store::ClientTaskRead::Busy);
        #[cfg(test)]
        if let Some((_, (arrived, release))) =
            READ_AFTER_SQL.remove(&manager.base_path.join(tenant))
        {
            arrived.notify_one();
            release.notified().await;
        }
        if context.check_current(self).is_err() {
            return HaTaskRead::NotPublished;
        }
        match read {
            crate::index::version_store::ClientTaskRead::Published(last_seq) => {
                let confirmed = context.upload.confirmed.load(Ordering::Acquire);
                let applied = context.upload.applied.load(Ordering::Acquire);
                if last_seq > 0 && last_seq <= confirmed && last_seq <= applied {
                    HaTaskRead::Published(last_seq)
                } else {
                    HaTaskRead::NotPublished
                }
            }
            crate::index::version_store::ClientTaskRead::Busy => HaTaskRead::NotPublished,
            crate::index::version_store::ClientTaskRead::Unknown => {
                let upload = &context.upload;
                if context.check_current(self).is_err() || self.admit(tenant).is_err() {
                    return HaTaskRead::NotPublished;
                }
                let probe = tokio::time::timeout(
                    UNKNOWN_PROBE_BUDGET,
                    fencing::observe_running_writer(manager, &upload.config, tenant, upload, true),
                )
                .await;
                if matches!(probe, Ok(Ok(())))
                    && context.check_current(self).is_ok()
                    && self.admit(tenant).is_ok()
                {
                    HaTaskRead::Unknown
                } else {
                    HaTaskRead::NotPublished
                }
            }
        }
    }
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
#[path = "client_task_read_tests.rs"]
mod client_task_read_tests;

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
