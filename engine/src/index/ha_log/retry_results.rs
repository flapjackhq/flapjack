//! Retry certificates share the save's durability, not a second append or fsync.
use super::*;
use crate::types::TaskInfo;
use std::{
    future::Future,
    sync::Mutex as StdMutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub const RETENTION_MS: u64 = 600_000;
pub const MAX_REPLY: usize = 256 * 1024;
// Lazy accounting ceiling: includes live replies/captures, not an upfront allocation.
pub const MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 200_000;
const FIELD: &str = "_flapjack_ha_retry";
pub(crate) const FILE: &str = "ha-retry-results.json";
#[cfg(test)]
pub(crate) static BEFORE_BOOTSTRAP: once_cell::sync::Lazy<
    dashmap::DashMap<PathBuf, Box<dyn FnOnce() + Send + Sync>>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Operations {
    Legacy(u32),
    Current(Vec<u32>),
}
impl Operations {
    fn numbers(&self) -> &[u32] {
        match self {
            Self::Legacy(n) => std::slice::from_ref(n),
            Self::Current(v) => v,
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Record {
    pub index: String,
    pub key: String,
    pub fingerprint: String,
    pub expires: u64,
    pub number: i64,
    pub ids: Vec<String>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<Vec<usize>>,
    #[serde(default)]
    pub received: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ordinals: Vec<Operations>,
    #[serde(skip)]
    pub groups: BTreeMap<String, Operations>,
    #[serde(default)]
    pub ordered: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cuts: BTreeMap<u32, u32>,
}
impl Record {
    pub fn cost(&self) -> usize {
        let ids: usize = self.ids.iter().map(|id| id.len() + 24).sum();
        let groups: usize = self.groups.keys().map(|id| id.len() + 64).sum();
        let operations: usize = self
            .ordinals
            .iter()
            .chain(self.groups.values())
            .map(|v| 32 + 4 * v.numbers().len())
            .sum();
        1024 + 4 * (ids + groups + operations + self.cuts.len() * 32)
            + self.generated.as_ref().map_or(0, |p| p.len() * 32)
    }
    pub fn short_key(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(hex::decode(&self.key[..32]).expect("validated retry key"))
    }
    pub fn set_operations(&mut self, ids: &[String], seen: &BTreeMap<u32, u64>) {
        self.ordinals.clear();
        self.cuts.clear();
        let mut groups = BTreeMap::<String, Vec<u32>>::new();
        for (n, id) in ids
            .iter()
            .enumerate()
            .filter(|(n, _)| !seen.contains_key(&(*n as u32)))
        {
            self.ordinals.push(Operations::Current(vec![n as u32]));
            groups.entry(id.clone()).or_default().push(n as u32);
        }
        self.groups = groups
            .into_iter()
            .map(|(id, n)| (id, Operations::Current(n)))
            .collect();
    }
    pub(crate) fn for_actions(
        mut self,
        actions: &[crate::index::write_queue::WriteAction],
        capture: bool,
    ) -> Self {
        if self.groups.is_empty() && self.ordinals.is_empty() {
            return self;
        }
        if self.ordered {
            self.cuts.clear();
            self.groups.clear();
            return self;
        }
        use crate::index::write_queue::WriteAction::*;
        let ids: BTreeSet<_> = actions
            .iter()
            .filter_map(|a| match a {
                Add(d) | Upsert(d) => Some(d.id.clone()),
                Delete(id) => Some(id.clone()),
                PartialUpdate(p) => Some(p.object_id.clone()),
                _ => None,
            })
            .collect();
        if capture {
            self.cuts = self.patch_cuts(actions, &ids);
        }
        if !self.groups.is_empty() {
            self.ordinals = ids
                .iter()
                .map(|id| {
                    self.groups
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| Operations::Current(vec![u32::MAX]))
                })
                .collect();
        }
        self.groups = ids.into_iter().zip(self.ordinals.iter().cloned()).collect();
        self
    }
    fn patch_cuts(
        &self,
        actions: &[crate::index::write_queue::WriteAction],
        ids: &BTreeSet<String>,
    ) -> BTreeMap<u32, u32> {
        use crate::index::write_queue::WriteAction::PartialUpdate;
        let mut bounds = BTreeMap::<&str, u32>::new();
        for action in actions {
            if let PartialUpdate(record) = action {
                for patch in &record.patches {
                    if let Some(n) = patch
                        .position
                        .and_then(|p| self.ordinals.get(p))
                        .and_then(|v| v.numbers().first())
                        .copied()
                    {
                        bounds
                            .entry(&record.object_id)
                            .and_modify(|old| *old = (*old).min(n))
                            .or_insert(n);
                    }
                }
            }
        }
        ids.iter()
            .enumerate()
            .filter_map(|(n, id)| bounds.get(id.as_str()).map(|cut| (n as u32, *cut)))
            .collect()
    }
    pub(crate) fn insert(&self, payload: &mut serde_json::Value) -> Result<()> {
        payload
            .as_object_mut()
            .ok_or_else(|| invalid("retry row is not an object"))?
            .insert(FIELD.into(), serde_json::to_value(self)?);
        Ok(())
    }
    fn validate(&self) -> Result<()> {
        crate::validate_index_name(&self.index)?;
        if self.key.len() != 64
            || self.fingerprint.len() != 64
            || !self
                .key
                .bytes()
                .chain(self.fingerprint.bytes())
                .all(|b| b.is_ascii_hexdigit())
            || chrono::DateTime::parse_from_rfc3339(&self.at).is_err()
            || (self.generated.is_none() && serde_json::to_vec(&self.ids)?.len() > MAX_REPLY)
            || self.cost() > MAX_BYTES
            || self
                .generated
                .as_ref()
                .is_some_and(|p| p.len() != self.ids.len() || p.windows(2).any(|v| v[0] >= v[1]))
            || self.expires == 0
        {
            return Err(invalid("invalid retry certificate"));
        }
        Ok(())
    }
}
pub fn read(payload: &serde_json::Value) -> Result<Option<Record>> {
    payload
        .get(FIELD)
        .map(|value| {
            let record: Record = serde_json::from_value(value.clone())?;
            record.validate()?;
            if record.number <= 0 {
                return Err(invalid("invalid retry task number"));
            }
            Ok(record)
        })
        .transpose()
}
pub(crate) fn attach(
    rows: &mut [crate::index::oplog::OpLogOperation],
    record: &Record,
) -> Result<()> {
    if record.generated.is_some() {
        let key = record.short_key();
        let cuts: BTreeMap<_, _> = record
            .groups
            .keys()
            .enumerate()
            .filter_map(|(n, id)| record.cuts.get(&(n as u32)).map(|cut| (id.as_str(), *cut)))
            .collect();
        let mut counts = BTreeMap::<String, usize>::new();
        if !record.ordered {
            for row in rows.iter() {
                if let Some(id) = row
                    .payload
                    .get("objectID")
                    .and_then(serde_json::Value::as_str)
                {
                    *counts.entry(id.to_owned()).or_default() += 1;
                }
            }
        }
        for (position, row) in rows.iter_mut().enumerate() {
            let id = row
                .payload
                .get("objectID")
                .and_then(serde_json::Value::as_str);
            let mut ordinal = if record.ordered {
                record.ordinals.get(position)
            } else {
                id.and_then(|id| record.groups.get(id))
            }
            .cloned()
            .unwrap_or_else(|| Operations::Current(vec![u32::MAX]));
            if let (Some(id), Operations::Current(operations)) = (id, &mut ordinal) {
                if !record.ordered && counts.get(id).is_some_and(|n| *n > 1) {
                    let cut = cuts
                        .get(id)
                        .ok_or_else(|| invalid("folded row has no operation boundary"))?;
                    match row.op_type.as_str() {
                        "delete" => operations.retain(|n| n < cut),
                        "upsert" => operations.retain(|n| n >= cut),
                        _ => return Err(invalid("unknown folded effect")),
                    }
                    if operations.is_empty() {
                        return Err(invalid("folded effect holds no operations"));
                    }
                }
            }
            RowMark(key.clone(), ordinal, record.expires).insert(&mut row.payload)?;
        }
    }
    let last = rows
        .last_mut()
        .ok_or_else(|| invalid("retry save has no final frame"))?;
    let mut record = record.clone();
    record.received = super::TaskFrame::read(&last.payload)?.map_or(0, |f| {
        if last.op_type == "task_complete" {
            0
        } else {
            f.total
        }
    });
    record.insert(&mut last.payload)
}

pub struct Capture {
    pub record: Record,
    generation: Option<uuid::Uuid>,
    valid: std::sync::atomic::AtomicBool,
    task: StdMutex<Option<TaskInfo>>,
    counted: std::sync::atomic::AtomicBool,
    ordered: std::sync::atomic::AtomicBool,
}
tokio::task_local! { static REQUEST: Arc<Capture>; }
impl Capture {
    pub fn new(record: Record, generation: Option<uuid::Uuid>) -> Result<Arc<Self>> {
        record.validate()?;
        Ok(Arc::new(Self {
            record,
            generation,
            valid: std::sync::atomic::AtomicBool::new(true),
            task: StdMutex::new(None),
            counted: std::sync::atomic::AtomicBool::new(false),
            ordered: std::sync::atomic::AtomicBool::new(false),
        }))
    }
    pub fn ordered_operations() {
        let _ = REQUEST.try_with(|c| c.ordered.store(true, Ordering::Release));
    }
    pub fn account_once(&self) -> bool {
        !self.counted.swap(true, Ordering::AcqRel)
    }
    pub fn accounting_delta(value: u64) -> u64 {
        if REQUEST.try_with(|_| ()).is_ok() {
            0
        } else {
            value
        }
    }
    pub fn invalidate(&self) {
        self.valid.store(false, Ordering::Release);
    }
    pub fn task(&self) -> Option<TaskInfo> {
        self.task.lock().unwrap().clone()
    }
    pub fn reply(&self) -> Record {
        let mut record = self.record.clone();
        if let Some(task) = self.task() {
            record.number = task.numeric_id;
        }
        record.groups.clear();
        record.ordinals.clear();
        record.cuts.clear();
        record
    }
    pub async fn run<F: Future>(self: &Arc<Self>, future: F) -> F::Output {
        REQUEST.scope(self.clone(), future).await
    }
}
pub(crate) fn bind(
    task: &TaskInfo,
    generation: Option<uuid::Uuid>,
    actions: &[crate::index::write_queue::WriteAction],
) -> Result<Option<Record>> {
    REQUEST
        .try_with(|capture| {
            if task.index_name() != Some(capture.record.index.as_str()) {
                return Ok(None);
            }
            if !capture.valid.load(Ordering::Acquire)
                || (capture.generation.is_some() && capture.generation != generation)
            {
                return Err(FlapjackError::WriteNotApplied);
            }
            let mut slot = capture.task.lock().unwrap();
            if slot.is_some() {
                return Err(invalid("retry request admitted more than one task"));
            }
            *slot = Some(task.clone());
            let mut record = capture.record.clone();
            record.number = task.numeric_id;
            record.ordered = capture.ordered.load(Ordering::Acquire);
            Ok(Some(record.for_actions(actions, true)))
        })
        .unwrap_or(Ok(None))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RowMark(pub String, pub Operations, pub u64);
impl RowMark {
    pub(crate) fn insert(&self, payload: &mut serde_json::Value) -> Result<()> {
        payload
            .as_object_mut()
            .ok_or_else(|| invalid("retry row is not an object"))?
            .insert("_r".into(), serde_json::to_value(self)?);
        Ok(())
    }
    pub(crate) fn read(payload: &serde_json::Value) -> Result<Option<Self>> {
        payload
            .get("_r")
            .map(|v| {
                let mark: Self = serde_json::from_value(v.clone())?;
                if mark.0.len() != 22
                    || !mark
                        .0
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                    || mark.2 == 0
                    || mark.1.numbers().is_empty()
                    || mark.1.numbers().windows(2).any(|v| v[0] >= v[1])
                {
                    return Err(invalid("invalid retry row mark"));
                }
                Ok(mark)
            })
            .transpose()
    }
}
pub type Progress = (u64, BTreeMap<u32, u64>);
#[derive(Default, Serialize, Deserialize)]
pub struct Ledger {
    pub through: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_until: Option<u64>,
    pub entries: BTreeMap<String, (u64, Record)>,
    #[serde(default)]
    pub progress: BTreeMap<String, Progress>,
    #[serde(default)]
    pub operation_marks: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_prefix: Option<super::FramePrefix>,
    #[serde(skip)]
    pub bytes: usize,
}
impl Ledger {
    pub fn prune(&mut self) {
        self.frame_prefix = self.frame_prefix.take().filter(super::FramePrefix::live);
        self.entries.retain(|_, (_, r)| r.expires > now_ms());
        self.progress.retain(|_, (expiry, _)| *expiry > now_ms());
        self.bytes = self.entries.values().map(|(_, r)| r.cost()).sum::<usize>()
            + self
                .progress
                .values()
                .map(|(_, rows)| 128 + rows.len() * 128)
                .sum::<usize>()
            + self
                .frame_prefix
                .as_ref()
                .map_or(0, super::FramePrefix::cost);
    }
    pub fn insert(&mut self, sequence: u64, record: Record) -> Result<()> {
        if self.entries.len().is_multiple_of(1024) || self.bytes + record.cost() > MAX_BYTES {
            self.prune();
        }
        let old = self.entries.get(&record.key).map_or(0, |(_, r)| r.cost());
        if self.bytes - old + record.cost() > MAX_BYTES
            || (old == 0 && self.entries.len() >= MAX_ENTRIES)
        {
            return Err(invalid("retry retention capacity reached"));
        }
        self.bytes = self.bytes - old + record.cost();
        self.entries.insert(record.key.clone(), (sequence, record));
        Ok(())
    }
    fn observe(&mut self, row: &crate::index::oplog::OpLogEntry) -> Result<()> {
        let previous = self
            .frame_prefix
            .as_ref()
            .map_or(0, super::FramePrefix::cost);
        let completed = super::FramePrefix::observe(&mut self.frame_prefix, row)?;
        self.bytes = self.bytes - previous
            + self
                .frame_prefix
                .as_ref()
                .map_or(0, super::FramePrefix::cost);
        if self.bytes > MAX_BYTES {
            return Err(invalid("retry frame capacity reached"));
        }
        if let Some(mark) = RowMark::read(&row.payload)?.filter(|m| m.2 > now_ms()) {
            if self.progress.len() >= MAX_ENTRIES || self.bytes + 256 > MAX_BYTES {
                return Err(invalid("retry progress capacity reached"));
            }
            let eligible = super::TaskFrame::read(&row.payload)?.is_some_and(|f| f.eligible);
            if !self.progress.contains_key(&mark.0) {
                self.bytes += 128;
            }
            let progress = self
                .progress
                .entry(mark.0)
                .or_insert((mark.2, BTreeMap::new()));
            for operation in mark.1.numbers() {
                if !progress.1.contains_key(operation) {
                    if self.bytes + 128 > MAX_BYTES {
                        return Err(invalid("retry operation capacity reached"));
                    }
                    self.bytes += 128;
                }
                let seq = if eligible && matches!(&mark.1, Operations::Current(_)) {
                    row.seq
                } else {
                    0
                };
                progress
                    .1
                    .entry(*operation)
                    .and_modify(|old| {
                        if seq == 0 {
                            *old = 0;
                        }
                    })
                    .or_insert(seq);
            }
        }
        if let Some(record) = read(&row.payload)? {
            if record.expires > now_ms() {
                // Ineligible/partial tasks reserve the ID but cannot
                // manufacture success or re-execute their valid rows.
                let seq = if completed == Some(record.number) {
                    row.seq
                } else {
                    0
                };
                let key = record.short_key();
                self.insert(seq, record)?;
                if seq > 0 {
                    if let Some((_, rows)) = self.progress.remove(&key) {
                        self.bytes -= 128 + rows.len() * 128;
                    }
                }
            }
        }
        Ok(())
    }
    /// First protected use establishes durable ownership once. A caller may
    /// have waited while native APPLY advanced; load that applied prefix too.
    /// Existing checkpoints are read, never replaced by an older cold caller.
    pub fn load_owned(
        oplog: &crate::index::oplog::OpLog,
        path: &Path,
        through: u64,
    ) -> Result<Self> {
        let owner = ProjectionOwner::acquire_blocking(path)?;
        let exists = owner.source.join(FILE).try_exists()?;
        let through = through.max(oplog.committed_seq()?.unwrap_or(0));
        let mut ledger = Self::load(oplog, &owner.source, through)?;
        let resumed = ledger.off_until.take().is_some();
        if !exists || resumed {
            persist(&ledger, &owner.source)?;
        }
        Ok(ledger)
    }
    fn stored(path: &Path) -> Result<Option<Self>> {
        match std::fs::File::open(path.join(FILE)) {
            Ok(file) => {
                if file.metadata()?.len() > MAX_BYTES as u64 {
                    return Err(invalid("retry checkpoint too large"));
                }
                Ok(Some(serde_json::from_reader(file)?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    pub fn load(oplog: &crate::index::oplog::OpLog, path: &Path, through: u64) -> Result<Self> {
        Self::load_from(oplog, path, through, Self::stored(path)?)
    }
    fn load_from(
        oplog: &crate::index::oplog::OpLog,
        path: &Path,
        through: u64,
        stored: Option<Self>,
    ) -> Result<Self> {
        let mut ledger = match stored {
            Some(ledger) => ledger,
            None => {
                #[cfg(test)]
                if let Some((_, action)) = BEFORE_BOOTSTRAP.remove(path) {
                    action();
                }
                let start = oplog
                    .first_replacement_sequence()?
                    .map_or(through, |seq| seq.saturating_sub(1).min(through));
                if path.join(FILE).exists() {
                    return Self::load(oplog, path, through);
                }
                Self {
                    through: start,
                    ..Self::default()
                }
            }
        };
        if ledger
            .frame_prefix
            .as_ref()
            .is_some_and(|frame| !frame.valid_at(path, ledger.through))
        {
            return Err(invalid("retry frame checkpoint outside prefix"));
        }
        if ledger.through > through {
            // A newer live projection cannot be clamped into an older snapshot:
            // it may have consumed that snapshot's unfinished frame. Rebuild
            // ONLY the frozen prefix, or refuse if retention already erased it.
            if through > 0 && oplog.first_replacement_sequence()? != Some(1) {
                return Err(invalid("frozen retry prefix was retired"));
            }
            ledger = Self {
                off_until: ledger.off_until,
                ..Self::default()
            };
        }
        if !ledger.operation_marks {
            for (_, rows) in ledger.progress.values_mut() {
                for seq in rows.values_mut() {
                    *seq = 0;
                }
            }
            ledger.operation_marks = true;
        }
        if ledger.progress.len() > MAX_ENTRIES
            || ledger
                .progress
                .values()
                .any(|(_, rows)| rows.values().any(|seq| *seq > ledger.through))
        {
            return Err(invalid("retry progress checkpoint outside prefix"));
        }
        for (_, rows) in ledger.progress.values_mut() {
            rows.retain(|_, seq| *seq <= through);
        }
        if ledger.entries.len() > MAX_ENTRIES {
            return Err(invalid("too many retry certificates"));
        }
        for (key, (sequence, record)) in &ledger.entries {
            record.validate()?;
            if key != &record.key || record.number <= 0 || *sequence > ledger.through {
                return Err(invalid("retry checkpoint outside prefix"));
            }
        }
        ledger
            .entries
            .retain(|_, (seq, record)| *seq <= through && path.ends_with(&record.index));
        ledger.through = ledger.through.min(through);
        ledger.prune();
        if ledger.bytes > MAX_BYTES {
            return Err(invalid("retry checkpoint memory bound"));
        }
        while ledger.through < through {
            let rows = oplog.read_committed_bounded(ledger.through, MAX_ENTRIES_BYTES)?;
            let rows: Vec<_> = rows
                .into_iter()
                .take_while(|row| row.seq <= through)
                .collect();
            if rows.is_empty() {
                return Err(invalid("missing retry recovery suffix"));
            }
            for row in &rows {
                ledger.observe(row)?;
            }
            ledger.through = rows.last().unwrap().seq;
        }
        ledger.prune();
        Ok(ledger)
    }
}

/// Certify the reply against this generation's applied and remote frontiers.
pub fn published(log: &HaLog, context: &HaIndexContext, sequence: u64) -> bool {
    context.check_current(log).is_ok()
        && sequence > 0
        && sequence <= context.upload.applied.load(Ordering::Acquire)
        && sequence <= context.upload.confirmed.load(Ordering::Acquire)
}
/// A recovered certificate has no live task-map entry. Wait on its exact
/// canonical position, within the request's existing acknowledgement deadline.
pub async fn wait_published(
    log: &HaLog,
    context: &HaIndexContext,
    sequence: u64,
    deadline: tokio::time::Instant,
) -> Result<()> {
    if sequence == 0 {
        return Err(FlapjackError::WriteAckTimeout);
    }
    tokio::time::timeout_at(deadline, async {
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(FlapjackError::WriteAckTimeout);
            }
            context.check_current(log)?;
            context.check_not_retired()?;
            if context.upload.held.lock().unwrap().is_some() {
                return Err(FlapjackError::WriteAckTimeout);
            }
            if published(log, context, sequence) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| FlapjackError::WriteAckTimeout)?
}
// A map lock protects only weak-owner lookup, never filesystem IO. Dead
// entries are reclaimed on every lookup; an in-flight operation owns its gate.
fn checkpoint_owner(source: &Path) -> Result<Arc<tokio::sync::Mutex<()>>> {
    type Owners = BTreeMap<PathBuf, std::sync::Weak<tokio::sync::Mutex<()>>>;
    static OWNERS: once_cell::sync::Lazy<StdMutex<Owners>> =
        once_cell::sync::Lazy::new(|| StdMutex::new(BTreeMap::new()));
    let path = std::fs::canonicalize(source)?;
    let mut owners = OWNERS
        .lock()
        .map_err(|_| invalid("retry owners poisoned"))?;
    owners.retain(|_, gate| gate.strong_count() > 0);
    if let Some(owner) = owners.get(&path).and_then(std::sync::Weak::upgrade) {
        return Ok(owner);
    }
    let owner = Arc::new(tokio::sync::Mutex::new(()));
    owners.insert(path, Arc::downgrade(&owner));
    Ok(owner)
}
/// Shared with snapshot freeze and physical trim, not only the JSON write.
/// Move this owner into blocking work so cancellation cannot release it early.
/// Acquire before native/apply/copy/segment guards; no reverse-order waiting.
#[must_use]
pub(crate) struct ProjectionOwner {
    source: PathBuf,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}
impl ProjectionOwner {
    pub(crate) async fn acquire(source: &Path) -> Result<Self> {
        let source = std::fs::canonicalize(source)?;
        let gate = checkpoint_owner(&source)?;
        let guard = gate.lock_owned().await;
        Ok(Self {
            source,
            _guard: guard,
        })
    }
    pub(crate) fn acquire_blocking(source: &Path) -> Result<Self> {
        // Synchronous recovery must not depend on an async caller's coop budget.
        futures::executor::block_on(tokio::task::unconstrained(Self::acquire(source)))
    }
    pub(crate) fn persist_retirement(&self, ledger: &Ledger) -> Result<u64> {
        persist(ledger, &self.source)
    }

    pub(crate) fn checkpoint(
        &self,
        oplog: &crate::index::oplog::OpLog,
        staged: &Path,
        through: u64,
    ) -> Result<u64> {
        checkpoint_locked(oplog, &self.source, staged, through)
    }
}

fn persist(ledger: &Ledger, staged: &Path) -> Result<u64> {
    let bytes = serde_json::to_vec(ledger)?;
    crate::index::utils::atomic_write(&staged.join(FILE), &bytes)?;
    Ok(bytes.len() as u64)
}

/// Persist the projection before a snapshot may retire its source rows. No save
/// waits for this checkpoint, and the staged copy has exactly `through`'s prefix.
/// Empty projections retain the trim frontier too; a fresh process has no
/// reliable in-memory hint about certificates in the retained log.
pub(crate) fn checkpoint(
    oplog: &crate::index::oplog::OpLog,
    source: &Path,
    staged: &Path,
    through: u64,
) -> Result<u64> {
    ProjectionOwner::acquire_blocking(source)?.checkpoint(oplog, staged, through)
}
fn checkpoint_locked(
    oplog: &crate::index::oplog::OpLog,
    source: &Path,
    staged: &Path,
    through: u64,
) -> Result<u64> {
    let stored = Ledger::stored(source)?;
    if std::fs::canonicalize(source)? == std::fs::canonicalize(staged)?
        && stored
            .as_ref()
            .is_some_and(|ledger| ledger.through > through)
    {
        let latest = stored.as_ref().unwrap().through;
        if latest > oplog.committed_seq()?.unwrap_or(0) {
            return Err(invalid("retry checkpoint exceeds applied prefix"));
        }
        Ledger::load_from(oplog, source, latest, stored)?;
        return Ok(source.join(FILE).metadata()?.len());
    }
    let ledger = Ledger::load_from(oplog, source, through, stored)?;
    persist(&ledger, staged)
}

/// Read and validate the frozen prefix once at activation, without replaying
/// later log rows or doing filesystem IO inside native task certification.
pub(super) fn stored_frame(
    oplog: &crate::index::oplog::OpLog,
    path: &Path,
) -> Result<Option<super::FramePrefix>> {
    let Some(stored) = Ledger::stored(path)? else {
        return Ok(None);
    };
    let through = stored.through;
    if through > oplog.committed_seq()?.unwrap_or(0) {
        return Err(invalid("retry task checkpoint exceeds applied prefix"));
    }
    Ok(Ledger::load_from(oplog, path, through, Some(stored))?.frame_prefix)
}

#[cfg(test)]
#[path = "retry_results_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "retry_split_frame_tests.rs"]
mod split_frame_tests;

#[cfg(test)]
#[path = "retry_checkpoint_tests.rs"]
mod checkpoint_tests;

#[cfg(test)]
#[path = "retry_frame_projection_tests.rs"]
mod frame_projection_tests;

#[cfg(test)]
#[path = "retry_projection_owner_tests.rs"]
mod projection_owner_tests;
