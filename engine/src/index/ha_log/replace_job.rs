//! Engine-owned HA replacement jobs, kept on the destination's writer.
//!
//! This registry is the single owner of two facts the write worker reads:
//! whether a job is open for an index, and that index's job counter, raised
//! once when a job opens and once when it ends. Stage admission uses the first
//! to refuse another id's stage while a job is open.
//!
//! A job is `committed <seq>` only once its commit row is in the log. The one
//! commit effect that the live worker, followers and recovery share
//! (`write_queue::ha_replace::apply`) notes the row's local sequence for its id
//! (`record_applied`); the job stays `committing` until
//! `IndexManager::decide_replace_jobs` finds that sequence at or below the
//! index's confirmed upload position with this id's commit row at it. A row
//! that the log holds under another row at that sequence, or that is neither
//! in the log nor local any more (a writer deposed before its upload, then
//! restored), ends the job `failed commit row not in the log`. A decided
//! record is final; an undecided record is never believed by itself, so a
//! record that outlives a restore cannot answer `committed`.
//!
//! A job never outlives its process. A record left unfinished by an earlier
//! process is never reopened and never run again. Loading the destination
//! runs today's recovery, which re-applies any commit row in the local log
//! above the watermark (and so notes it); a record with no applied commit row
//! after that is `failed restarted`.
use super::{replace_commit, replace_stage};
use crate::error::{FlapjackError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const JOB_DIR: &str = ".ha_replace_jobs";
/// Terminal records answer a repeated start or read for this long.
pub const TERMINAL_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const RESTARTED: &str = "restarted";
pub const NOT_IN_LOG: &str = "commit row not in the log";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Staging,
    Committing,
    Committed,
    Failed,
}

impl Phase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::Failed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    pub id: String,
    pub destination: String,
    pub source: String,
    pub phase: Phase,
    pub parts: u64,
    #[serde(default)]
    pub committed_seq: Option<u64>,
    #[serde(default)]
    pub reason: Option<String>,
    pub started_at_ms: i64,
    #[serde(default)]
    pub ended_at_ms: Option<i64>,
    /// The local sequence at which this job's commit row was applied, until
    /// the log decides it. Never believed by itself.
    #[serde(default)]
    pub applied_seq: Option<u64>,
}

impl JobRecord {
    /// The wire state: `staging <parts>`, `committing`, `committed <seq>`,
    /// `failed <reason>`.
    pub fn state(&self) -> String {
        match self.phase {
            Phase::Staging => format!("staging {}", self.parts),
            Phase::Committing => "committing".into(),
            Phase::Committed => format!("committed {}", self.committed_seq.unwrap_or(0)),
            Phase::Failed => format!("failed {}", self.reason.as_deref().unwrap_or("")),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    /// A new job was saved and its window opened.
    Started(JobRecord),
    /// The id already names this replacement: the same job, also after it ended.
    Existing(JobRecord),
    /// The id already names a replacement with another source or destination.
    DifferentReplacement,
    /// Another id's job is open for this destination.
    Busy,
}

/// What the log says about a job, as `decide` records it.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Its commit row is in the log at this sequence.
    Committed(u64),
    /// Its commit row is not in the log and never will be.
    NotInLog,
    /// No commit row of it was applied before the process ended.
    Restarted,
}

struct Entry {
    record: JobRecord,
    /// Left unfinished by an earlier process and not yet decided from the log.
    restarted: bool,
}

#[derive(Default)]
struct Inner {
    jobs: HashMap<String, Entry>,
    /// destination -> id of its one open job
    open: HashMap<String, String>,
    counters: HashMap<String, u64>,
}

pub struct ReplaceJobs {
    dir: PathBuf,
    inner: Mutex<Inner>,
}

/// Job ids are opaque tokens (the API sends a hex digest). They name the stage
/// folder and the record file, so they share the stage id rule.
pub fn valid_job_id(id: &str) -> bool {
    replace_stage::valid_id(id)
}

fn conflict(message: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!("{}{message}", replace_stage::CONFLICT))
}

impl ReplaceJobs {
    /// Load every readable record under `base`. Unfinished records are kept as
    /// restarted: never open, decided later from the log.
    pub fn load(base: &Path, now_ms: i64) -> Self {
        let dir = base.join(JOB_DIR);
        let mut inner = Inner::default();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(stem) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".json"))
                else {
                    continue;
                };
                let record = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<JobRecord>(&bytes).ok());
                match record {
                    Some(record) if record.id == stem && valid_job_id(stem) => {
                        let restarted = !record.phase.is_terminal();
                        inner
                            .jobs
                            .insert(record.id.clone(), Entry { record, restarted });
                    }
                    _ => {
                        tracing::warn!(path = %path.display(), "unreadable replacement job record ignored")
                    }
                }
            }
        }
        let jobs = Self {
            dir,
            inner: Mutex::new(inner),
        };
        jobs.prune(&mut jobs.inner.lock().unwrap(), now_ms);
        jobs
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn persist(&self, record: &JobRecord) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        crate::index::atomic_write_file(&self.path(&record.id), &serde_json::to_vec(record)?)?;
        Ok(())
    }

    fn prune(&self, inner: &mut Inner, now_ms: i64) {
        let expired: Vec<String> = inner
            .jobs
            .values()
            .filter(|entry| {
                entry.record.phase.is_terminal()
                    && entry
                        .record
                        .ended_at_ms
                        .is_some_and(|ended| ended.saturating_add(TERMINAL_RETENTION_MS) < now_ms)
            })
            .map(|entry| entry.record.id.clone())
            .collect();
        for id in expired {
            match std::fs::remove_file(self.path(&id)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(id, %error, "expired replacement job record not removed");
                    continue;
                }
            }
            inner.jobs.remove(&id);
        }
    }

    /// Save a new job and open its window, or answer the job this id already
    /// names. The second-id check and the insert hold one lock, so concurrent
    /// starts of one id make one job and two ids never both open.
    pub fn begin(&self, id: &str, destination: &str, source: &str, now_ms: i64) -> Result<Begin> {
        let mut inner = self.inner.lock().unwrap();
        self.prune(&mut inner, now_ms);
        if let Some(entry) = inner.jobs.get(id) {
            if entry.record.destination != destination || entry.record.source != source {
                return Ok(Begin::DifferentReplacement);
            }
            return Ok(Begin::Existing(entry.record.clone()));
        }
        if inner.open.contains_key(destination) {
            return Ok(Begin::Busy);
        }
        let record = JobRecord {
            id: id.to_owned(),
            destination: destination.to_owned(),
            source: source.to_owned(),
            phase: Phase::Staging,
            parts: 0,
            committed_seq: None,
            reason: None,
            started_at_ms: now_ms,
            ended_at_ms: None,
            applied_seq: None,
        };
        // Nothing is opened unless the record is durable.
        self.persist(&record)?;
        inner.jobs.insert(
            id.to_owned(),
            Entry {
                record: record.clone(),
                restarted: false,
            },
        );
        inner.open.insert(destination.to_owned(), id.to_owned());
        *inner.counters.entry(destination.to_owned()).or_default() += 1;
        Ok(Begin::Started(record))
    }

    /// The record and whether it still awaits its restart decision.
    pub fn get(&self, id: &str) -> Option<(JobRecord, bool)> {
        let inner = self.inner.lock().unwrap();
        inner
            .jobs
            .get(id)
            .map(|entry| (entry.record.clone(), entry.restarted))
    }

    /// Progress lives in memory only: after a restart a job's outcome is
    /// decided from the log, never from its part count.
    pub fn record_parts(&self, id: &str, parts: u64) {
        if let Some(entry) = self.inner.lock().unwrap().jobs.get_mut(id) {
            if entry.record.phase == Phase::Staging {
                entry.record.parts = parts;
            }
        }
    }

    /// Called before the commit row is submitted. After it the job ends only
    /// by the log's decision, or by the worker refusing the row unnumbered
    /// (`fail`).
    pub fn mark_committing(&self, id: &str) {
        if let Some(entry) = self.inner.lock().unwrap().jobs.get_mut(id) {
            if entry.record.phase == Phase::Staging {
                entry.record.phase = Phase::Committing;
            }
        }
    }

    /// End a running job that has no applied commit row: `failed <reason>`,
    /// and close its window. The window closes even if the record cannot be
    /// saved. A job already decided keeps its decision and is not saved again.
    pub fn fail(&self, id: &str, reason: String, now_ms: i64) -> Result<JobRecord> {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner
            .jobs
            .get_mut(id)
            .ok_or_else(|| FlapjackError::InvalidQuery(format!("unknown replacement job {id}")))?;
        let decided = entry.record.phase.is_terminal();
        if !decided {
            entry.record.phase = Phase::Failed;
            entry.record.reason = Some(reason);
            entry.record.ended_at_ms = Some(now_ms);
        }
        let record = entry.record.clone();
        Self::close(&mut inner, &record.destination, id);
        if !decided {
            self.persist(&record)?;
        }
        Ok(record)
    }

    /// The commit effect applied row `seq` of `destination`. For a job of that
    /// id (a no-op for any other id, such as an import, and on peers that hold
    /// no record) notes the sequence and ends its window, so the next job may
    /// start; the job stays `committing` until the log decides it. Never fails
    /// the commit: if the note cannot be saved it is logged and kept in
    /// memory, and after a restart recovery or the committed marker supplies
    /// the sequence again.
    pub fn record_applied(&self, destination: &str, id: &str, seq: u64) {
        let mut inner = self.inner.lock().unwrap();
        let Some(entry) = inner.jobs.get_mut(id) else {
            return;
        };
        if entry.record.destination != destination || entry.record.phase.is_terminal() {
            return;
        }
        entry.record.phase = Phase::Committing;
        entry.record.applied_seq = Some(seq);
        entry.restarted = false;
        if let Err(error) = self.persist(&entry.record) {
            tracing::warn!(id, %error, "applied replacement commit noted in memory only");
        }
        Self::close(&mut inner, destination, id);
    }

    /// Close a window without deciding the outcome: a stopped job whose commit
    /// row may already be in the log is decided from the log later.
    pub fn abandon_window(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(destination) = inner.jobs.get(id).map(|e| e.record.destination.clone()) else {
            return;
        };
        Self::close(&mut inner, &destination, id);
    }

    fn close(inner: &mut Inner, destination: &str, id: &str) {
        if inner.open.get(destination).map(String::as_str) == Some(id) {
            inner.open.remove(destination);
            *inner.counters.entry(destination.to_owned()).or_default() += 1;
        }
    }

    /// This destination's jobs that await the log: (id, applied sequence,
    /// left unfinished by an earlier process).
    pub fn undecided(&self, destination: &str) -> Vec<(String, Option<u64>, bool)> {
        let inner = self.inner.lock().unwrap();
        inner
            .jobs
            .values()
            .filter(|entry| entry.record.destination == destination)
            .filter(|entry| entry.restarted || entry.record.applied_seq.is_some())
            .filter(|entry| !entry.record.phase.is_terminal())
            .map(|entry| {
                let record = &entry.record;
                (record.id.clone(), record.applied_seq, entry.restarted)
            })
            .collect()
    }

    /// Record what the log says about an undecided job. Final: a decided job
    /// is never decided again. The decision holds in memory even if its record
    /// cannot be saved (the next process decides it again, the same way), so a
    /// failed write never makes the destination's jobs unanswerable.
    pub fn decide(&self, id: &str, decision: Decision, now_ms: i64) {
        let mut inner = self.inner.lock().unwrap();
        let Some(entry) = inner.jobs.get_mut(id) else {
            return;
        };
        if entry.record.phase.is_terminal() {
            return;
        }
        let record = &mut entry.record;
        match decision {
            Decision::Committed(seq) => {
                record.phase = Phase::Committed;
                record.committed_seq = Some(seq);
                record.applied_seq = Some(seq);
            }
            Decision::NotInLog => {
                record.phase = Phase::Failed;
                record.reason = Some(NOT_IN_LOG.into());
            }
            Decision::Restarted => {
                record.phase = Phase::Failed;
                record.reason = Some(RESTARTED.into());
            }
        }
        record.ended_at_ms = Some(now_ms);
        entry.restarted = false;
        if let Err(error) = self.persist(&entry.record) {
            tracing::warn!(id, %error, "replacement job decided but not saved");
        }
    }

    /// For the write worker: the id of the job open for this index, if any.
    pub fn open_job(&self, destination: &str) -> Option<String> {
        self.inner.lock().unwrap().open.get(destination).cloned()
    }

    /// For the write worker: raised once when a job opens and once when it
    /// ends. A handler that notes it before reading an old record can tell at
    /// numbering whether a whole job started or ended in between.
    pub fn job_counter(&self, destination: &str) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .counters
            .get(destination)
            .copied()
            .unwrap_or(0)
    }

    /// While a job is open, refuse a stage row of another id: today's part 0
    /// of a new id would discard the job's stage on every peer. Stages with
    /// no job open (imports through the API) keep today's behaviour.
    pub fn refuse_foreign_stage(&self, destination: &str, stage_id: &str) -> Result<()> {
        match self.open_job(destination) {
            Some(open) if open != stage_id => {
                Err(conflict("another replacement job is open for this index"))
            }
            _ => Ok(()),
        }
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The source's vectors, read record by record beside its stored fields.
/// Tantivy's stored documents never hold `_vectors` (they are stripped before
/// indexing), so the job adds each record's vector from the source's vector
/// index under the one userProvided embedder both indexes declare. Today's
/// stage admission (`resolve_vectors`) then resolves them as for any staged
/// record, and the commit effect installs them on every peer.
#[cfg(feature = "vector-search")]
pub struct SourceVectors {
    embedder: String,
    index: std::sync::Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>,
}

#[cfg(feature = "vector-search")]
impl SourceVectors {
    /// One hash lookup and one copy of the vector's floats per record.
    pub fn attach(&self, record: &mut serde_json::Value) -> std::result::Result<(), String> {
        let id = record
            .as_object()
            .and_then(|record| crate::types::Document::json_identity(record).ok())
            .ok_or("source record has no id")?
            .0
            .into_owned();
        let vector = self
            .index
            .read()
            .map_err(|_| "source vectors unreadable: lock poisoned".to_owned())?
            .get(&id)
            .map_err(|error| format!("source vectors unreadable: {error}"))?;
        if let (Some(vector), Some(fields)) = (vector, record.as_object_mut()) {
            let numbers: Vec<serde_json::Value> =
                vector.iter().map(|v| vector_number(*v)).collect();
            fields.insert(
                "_vectors".into(),
                serde_json::json!({ self.embedder.as_str(): numbers }),
            );
        }
        Ok(())
    }
}

/// The JSON number for one stored component, as the temp accepted it: the
/// shortest decimal that reads back as the same f32 (`0.1`, not the f64
/// widening `0.10000000149011612`), and a whole number without a fraction.
/// No representation the temp accepted for that f32 is shorter, so a record
/// measures no larger here than when the temp admitted it.
#[cfg(feature = "vector-search")]
fn vector_number(value: f32) -> serde_json::Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        return serde_json::Value::from(value as i64);
    }
    format!("{value}")
        .parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map(serde_json::Value::Number)
        .unwrap_or(serde_json::Value::Null)
}

#[cfg(feature = "vector-search")]
fn user_provided_embedders(
    settings: Option<&crate::index::settings::IndexSettings>,
) -> Vec<(String, Option<usize>, bool)> {
    settings
        .and_then(|settings| settings.embedders.as_ref())
        .map(|embedders| {
            embedders
                .iter()
                .filter(|(_, json)| !json.is_null())
                .map(|(name, json)| {
                    let config = serde_json::from_value::<crate::vector::config::EmbedderConfig>(
                        json.clone(),
                    )
                    .ok();
                    let user_provided = config.as_ref().is_some_and(|config| {
                        config.source == crate::vector::config::EmbedderSource::UserProvided
                    });
                    (
                        name.clone(),
                        config.and_then(|c| c.dimensions),
                        user_provided,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Decide, before anything is staged, whether every source vector can be
/// carried: `Ok(None)` when the source holds none, otherwise exactly one
/// userProvided embedder on the source that the destination declares with the
/// same dimensions. Anything else fails the job with a reason naming vectors,
/// rather than commit records without their vectors.
#[cfg(feature = "vector-search")]
pub fn plan_source_vectors(
    index: Option<std::sync::Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>>,
    vectors_on_disk: bool,
    source: Option<&crate::index::settings::IndexSettings>,
    destination: Option<&crate::index::settings::IndexSettings>,
) -> std::result::Result<Option<SourceVectors>, String> {
    let held = match &index {
        Some(index) => {
            let index = index
                .read()
                .map_err(|_| "source vectors unreadable: lock poisoned".to_owned())?;
            (!index.is_empty()).then(|| index.dimensions())
        }
        None if vectors_on_disk => {
            return Err("source vectors are on disk but not loaded".into());
        }
        None => None,
    };
    let (Some(dimensions), Some(index)) = (held, index) else {
        return Ok(None);
    };
    let declared = user_provided_embedders(source);
    let [(embedder, _, true)] = declared.as_slice() else {
        return Err(format!(
            "source vectors cannot be copied: the source declares {} embedders, not one userProvided embedder",
            declared.len()
        ));
    };
    let matches =
        user_provided_embedders(destination)
            .into_iter()
            .any(|(name, dims, user_provided)| {
                name == *embedder && user_provided && dims.is_none_or(|dims| dims == dimensions)
            });
    if !matches {
        return Err(format!(
            "source vectors cannot be copied: the destination has no userProvided embedder '{embedder}' of {dimensions} dimensions"
        ));
    }
    Ok(Some(SourceVectors {
        embedder: embedder.clone(),
        index,
    }))
}

impl crate::IndexManager {
    pub fn ha_replace_jobs(&self) -> &ReplaceJobs {
        self.ha_replace_jobs
            .get_or_init(|| ReplaceJobs::load(&self.base_path, now_ms()))
    }

    /// `plan_source_vectors` for a loaded source and its destination.
    #[cfg(feature = "vector-search")]
    pub fn ha_replace_source_vectors(
        &self,
        source: &str,
        destination: &str,
    ) -> std::result::Result<Option<SourceVectors>, String> {
        let on_disk = self
            .base_path
            .join(source)
            .join(crate::index::write_queue::PERSISTED_VECTORS_DIR)
            .exists();
        plan_source_vectors(
            self.get_vector_index(source),
            on_disk,
            self.get_settings(source).as_deref(),
            self.get_settings(destination).as_deref(),
        )
    }

    /// Decide this destination's jobs that await the log. Loading the index
    /// first (for jobs an earlier process left) runs today's recovery to its
    /// end, which notes any commit row it re-applies. Blocking: callers run it
    /// off the async workers.
    pub fn decide_replace_jobs(&self, destination: &str) -> Result<()> {
        let jobs = self.ha_replace_jobs();
        let undecided = jobs.undecided(destination);
        if undecided.is_empty() {
            return Ok(());
        }
        let path = self.base_path.join(destination);
        if undecided.iter().any(|(_, _, restarted)| *restarted) && path.is_dir() {
            self.get_or_load(destination)?;
        }
        for (id, applied, restarted) in jobs.undecided(destination) {
            // An earlier process may have applied the row without saving its
            // note; the committed marker then names the row's sequence.
            let applied = match applied {
                Some(seq) => Some(seq),
                None if restarted && path.is_dir() => replace_commit::marker(&path)?
                    .filter(|marker| marker.id == id)
                    .map(|marker| marker.source_seq),
                None => None,
            };
            let decision = match applied {
                None if restarted => Some(Decision::Restarted),
                None => None,
                Some(seq) => match self.ha_replace_commit_in_log(destination, &id, seq)? {
                    Some(true) => Some(Decision::Committed(seq)),
                    Some(false) => Some(Decision::NotInLog),
                    None => None,
                },
            };
            if let Some(decision) = decision {
                jobs.decide(&id, decision, now_ms());
            }
        }
        Ok(())
    }

    /// Whether the log holds `id`'s commit row at `seq`: `Some(true)` when
    /// `seq` is at or below this index's confirmed upload position and the
    /// local row there is that commit; `Some(false)` when another row holds
    /// `seq`, or the row is neither local nor confirmed (a deposed writer's
    /// unconfirmed row that its restore discarded); `None` while the row is
    /// local and its upload is not yet confirmed. Below the confirmed position
    /// a row no longer kept locally is judged by the committed marker, and
    /// anything it cannot show is not believed.
    fn ha_replace_commit_in_log(
        &self,
        destination: &str,
        id: &str,
        seq: u64,
    ) -> Result<Option<bool>> {
        let Some(confirmed) = self
            .ha_log()
            .and_then(|log| log.confirmed_source_seq(destination))
        else {
            return Ok(None);
        };
        let row = match self.get_existing_oplog(destination)? {
            Some(oplog) => oplog.read_retained_row(seq)?,
            None => None,
        };
        Ok(match row {
            Some(row) => {
                let ours = row.op_type == "replace_commit"
                    && row.payload.get("id").and_then(|v| v.as_str()) == Some(id);
                match (ours, seq <= confirmed) {
                    (false, _) => Some(false),
                    (true, true) => Some(true),
                    (true, false) => None,
                }
            }
            None if seq <= confirmed => Some(
                replace_commit::marker(&self.base_path.join(destination))?
                    .is_some_and(|marker| marker.id == id && marker.source_seq == seq),
            ),
            None => Some(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn started(begin: Begin) -> JobRecord {
        match begin {
            Begin::Started(record) => record,
            other => panic!("expected a new job, got {other:?}"),
        }
    }

    #[test]
    fn begin_saves_record_opens_window_and_raises_counter() {
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        let id = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        assert_eq!(jobs.open_job("docs"), None);
        assert_eq!(jobs.job_counter("docs"), 0);
        let record = started(jobs.begin(id, "docs", "tmp", 10).unwrap());
        assert_eq!(record.state(), "staging 0");
        assert_eq!(jobs.open_job("docs").as_deref(), Some(id));
        assert_eq!(jobs.job_counter("docs"), 1);
        assert_eq!(jobs.open_job("other"), None);
        let saved: JobRecord = serde_json::from_slice(
            &std::fs::read(root.path().join(JOB_DIR).join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(saved, record);
    }

    #[test]
    fn same_id_answers_same_job_and_second_id_is_busy_until_the_job_ends() {
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        let first = started(jobs.begin("a1", "docs", "tmp", 1).unwrap());
        assert_eq!(
            jobs.begin("a1", "docs", "tmp", 2).unwrap(),
            Begin::Existing(first)
        );
        assert_eq!(
            jobs.begin("a1", "docs", "other-tmp", 2).unwrap(),
            Begin::DifferentReplacement
        );
        assert_eq!(jobs.begin("b2", "docs", "tmp", 2).unwrap(), Begin::Busy);
        // Another destination is independent.
        started(jobs.begin("c3", "second", "tmp2", 2).unwrap());
        jobs.record_parts("a1", 3);
        assert_eq!(jobs.get("a1").unwrap().0.state(), "staging 3");
        jobs.mark_committing("a1");
        assert_eq!(jobs.get("a1").unwrap().0.state(), "committing");
        jobs.record_applied("docs", "a1", 42);
        jobs.decide("a1", Decision::Committed(42), 5);
        let done = jobs.get("a1").unwrap().0;
        assert_eq!(done.state(), "committed 42");
        assert_eq!(jobs.open_job("docs"), None);
        assert_eq!(jobs.job_counter("docs"), 2, "raised at open and at end");
        // The ended job still answers its id; a new id may now open.
        assert_eq!(
            jobs.begin("a1", "docs", "tmp", 6).unwrap(),
            Begin::Existing(done)
        );
        started(jobs.begin("b2", "docs", "tmp", 6).unwrap());
        assert_eq!(jobs.job_counter("docs"), 3);
    }

    #[test]
    fn twenty_concurrent_starts_of_one_id_make_one_job() {
        let root = tempfile::tempdir().unwrap();
        let jobs = std::sync::Arc::new(ReplaceJobs::load(root.path(), 0));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(20));
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let jobs = std::sync::Arc::clone(&jobs);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    jobs.begin("same", "docs", "tmp", 1).unwrap()
                })
            })
            .collect();
        let results: Vec<Begin> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let new = results
            .iter()
            .filter(|r| matches!(r, Begin::Started(_)))
            .count();
        assert_eq!(new, 1, "{results:?}");
        assert!(results
            .iter()
            .all(|r| matches!(r, Begin::Started(j) | Begin::Existing(j) if j.id == "same")));
        assert_eq!(jobs.job_counter("docs"), 1);
    }

    #[test]
    fn foreign_stage_is_a_conflict_only_while_a_job_is_open() {
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        jobs.refuse_foreign_stage("docs", "import").unwrap();
        started(jobs.begin("job", "docs", "tmp", 1).unwrap());
        jobs.refuse_foreign_stage("docs", "job").unwrap();
        let error = jobs.refuse_foreign_stage("docs", "import").unwrap_err();
        assert!(replace_stage::is_conflict(&error), "{error}");
        jobs.refuse_foreign_stage("second", "import").unwrap();
        jobs.fail("job", "source index is gone".into(), 2).unwrap();
        jobs.refuse_foreign_stage("docs", "import").unwrap();
    }

    #[test]
    fn restart_keeps_terminal_records_and_leaves_unfinished_ones_to_the_log() {
        let root = tempfile::tempdir().unwrap();
        {
            let jobs = ReplaceJobs::load(root.path(), 0);
            started(jobs.begin("done", "docs", "tmp", 1).unwrap());
            jobs.record_applied("docs", "done", 7);
            jobs.decide("done", Decision::Committed(7), 2);
            started(jobs.begin("staged", "docs", "tmp", 3).unwrap());
            started(jobs.begin("commit", "other", "tmp2", 3).unwrap());
            jobs.mark_committing("commit");
            jobs.record_applied("other", "commit", 9);
            // Process ends here: neither "staged" nor "commit" was decided.
        }
        let jobs = ReplaceJobs::load(root.path(), 10);
        assert!(!jobs.get("done").unwrap().1);
        assert_eq!(jobs.get("done").unwrap().0.state(), "committed 7");
        // Restarted jobs are never open: another id may start at once.
        assert_eq!(jobs.open_job("docs"), None);
        assert_eq!(jobs.open_job("other"), None);
        assert_eq!(
            jobs.undecided("docs"),
            vec![("staged".to_owned(), None, true)]
        );
        // The applied note survives, but is never believed by itself.
        assert_eq!(
            jobs.undecided("other"),
            vec![("commit".to_owned(), Some(9), true)]
        );
        assert_eq!(jobs.get("commit").unwrap().0.state(), "committing");
        jobs.decide("staged", Decision::Restarted, 11);
        jobs.decide("commit", Decision::NotInLog, 11);
        // Decided once: a later decision (or an import's row) changes nothing.
        jobs.decide("commit", Decision::Committed(9), 12);
        jobs.record_applied("other", "commit", 9);
        let reloaded = ReplaceJobs::load(root.path(), 13);
        for jobs in [&jobs, &reloaded] {
            assert_eq!(jobs.get("staged").unwrap().0.state(), "failed restarted");
            assert_eq!(
                jobs.get("commit").unwrap().0.state(),
                "failed commit row not in the log"
            );
            assert!(jobs.undecided("docs").is_empty() && jobs.undecided("other").is_empty());
        }
    }

    #[test]
    fn an_applied_commit_waits_for_the_log_and_ends_the_window_once() {
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        started(jobs.begin("job", "docs", "tmp", 0).unwrap());
        jobs.mark_committing("job");
        // Another destination's row of the same id is not this job's.
        jobs.record_applied("second", "job", 3);
        assert_eq!(jobs.undecided("docs"), vec![]);
        assert_eq!(jobs.open_job("docs").as_deref(), Some("job"));
        jobs.record_applied("docs", "job", 5);
        assert_eq!(jobs.get("job").unwrap().0.state(), "committing");
        assert_eq!(
            jobs.undecided("docs"),
            vec![("job".to_owned(), Some(5), false)]
        );
        // The next job may start: the window ends at the apply, counted once.
        assert_eq!(jobs.open_job("docs"), None);
        assert_eq!(jobs.job_counter("docs"), 2);
        jobs.decide("job", Decision::Committed(5), 1);
        assert_eq!(jobs.get("job").unwrap().0.state(), "committed 5");
        // An error the job's task meets afterwards changes nothing, and the
        // decided record is not saved again.
        let saved = std::fs::metadata(root.path().join(JOB_DIR).join("job.json"))
            .unwrap()
            .modified()
            .unwrap();
        let ended = jobs.fail("job", "end check failed".into(), 3).unwrap();
        assert_eq!(ended.state(), "committed 5");
        assert_eq!(
            std::fs::metadata(root.path().join(JOB_DIR).join("job.json"))
                .unwrap()
                .modified()
                .unwrap(),
            saved
        );
        assert_eq!(jobs.job_counter("docs"), 2);
        assert_eq!(
            ReplaceJobs::load(root.path(), 5)
                .get("job")
                .unwrap()
                .0
                .state(),
            "committed 5"
        );
        // A failed job is never revived by a later row of its id.
        started(jobs.begin("late", "docs", "tmp", 6).unwrap());
        jobs.fail("late", "refused".into(), 6).unwrap();
        jobs.record_applied("docs", "late", 9);
        assert_eq!(jobs.get("late").unwrap().0.state(), "failed refused");
    }

    #[cfg(unix)]
    #[test]
    fn records_that_cannot_be_saved_never_fail_the_commit_or_the_answer() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        started(jobs.begin("job", "docs", "tmp", 0).unwrap());
        started(jobs.begin("other", "second", "tmp", 0).unwrap());
        let dir = root.path().join(JOB_DIR);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        // The commit effect's note returns nothing to fail on; memory holds it.
        jobs.record_applied("docs", "job", 4);
        jobs.decide("other", Decision::Restarted, 2);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            jobs.undecided("docs"),
            vec![("job".to_owned(), Some(4), false)]
        );
        assert_eq!(jobs.open_job("docs"), None);
        assert_eq!(jobs.get("other").unwrap().0.state(), "failed restarted");
        // Unsaved, so the next process decides both again from the log.
        let reloaded = ReplaceJobs::load(root.path(), 3);
        assert_eq!(
            reloaded.undecided("docs"),
            vec![("job".to_owned(), None, true)]
        );
        assert_eq!(
            reloaded.undecided("second"),
            vec![("other".to_owned(), None, true)]
        );
    }

    #[test]
    fn terminal_records_are_kept_seven_days() {
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        started(jobs.begin("old", "docs", "tmp", 0).unwrap());
        jobs.fail("old", "x".into(), 0).unwrap();
        started(jobs.begin("running", "second", "tmp", 0).unwrap());
        let file = root.path().join(JOB_DIR).join("old.json");
        started(jobs.begin("next", "docs", "tmp", 7 * DAY).unwrap());
        assert!(jobs.get("old").is_some() && file.is_file());
        jobs.fail("next", "x".into(), 7 * DAY).unwrap();
        assert!(matches!(
            jobs.begin("other", "docs", "tmp", 7 * DAY + 1).unwrap(),
            Begin::Started(_)
        ));
        assert!(jobs.get("old").is_none() && !file.exists());
        // A running job is never pruned.
        assert!(jobs.get("running").is_some());
        assert!(ReplaceJobs::load(root.path(), 30 * DAY)
            .get("old")
            .is_none());
    }

    #[test]
    fn abandoned_window_closes_without_an_outcome() {
        let root = tempfile::tempdir().unwrap();
        let jobs = ReplaceJobs::load(root.path(), 0);
        started(jobs.begin("job", "docs", "tmp", 0).unwrap());
        jobs.mark_committing("job");
        jobs.abandon_window("job");
        assert_eq!(jobs.open_job("docs"), None);
        assert_eq!(jobs.job_counter("docs"), 2);
        assert_eq!(jobs.get("job").unwrap().0.state(), "committing");
        assert_eq!(
            ReplaceJobs::load(root.path(), 1).undecided("docs"),
            vec![("job".to_owned(), None, true)]
        );
    }

    #[cfg(feature = "vector-search")]
    #[test]
    fn source_vectors_are_carried_only_under_one_shared_user_provided_embedder() {
        use crate::index::settings::IndexSettings;
        use serde_json::json;
        let settings = |embedders: serde_json::Value| -> IndexSettings {
            serde_json::from_value(json!({ "embedders": embedders })).unwrap()
        };
        let user = settings(json!({"default": {"source": "userProvided", "dimensions": 3}}));
        let loaded = |ids: &[(&str, [f32; 3])]| {
            let mut index =
                crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
            for (id, vector) in ids {
                index.add(id, vector).unwrap();
            }
            Some(std::sync::Arc::new(std::sync::RwLock::new(index)))
        };
        // No vectors held: nothing to carry, whatever the settings say.
        assert!(plan_source_vectors(None, false, None, None)
            .unwrap()
            .is_none());
        assert!(plan_source_vectors(loaded(&[]), false, Some(&user), None)
            .unwrap()
            .is_none());
        // Persisted vectors that did not load must not be read as "none".
        let error = plan_source_vectors(None, true, Some(&user), Some(&user))
            .err()
            .unwrap();
        assert!(error.contains("vectors"), "{error}");

        let carried = plan_source_vectors(
            loaded(&[("a", [0.8, 0.6, 0.])]),
            false,
            Some(&user),
            Some(&user),
        )
        .unwrap()
        .unwrap();
        let mut with = json!({"_id": "a", "title": "x"});
        let mut without = json!({"_id": "b", "title": "y"});
        carried.attach(&mut with).unwrap();
        carried.attach(&mut without).unwrap();
        assert_eq!(with["_vectors"], json!({"default": [0.8, 0.6, 0]}));
        let back: Vec<f32> = serde_json::from_value(with["_vectors"]["default"].clone()).unwrap();
        assert_eq!(back, vec![0.8f32, 0.6, 0.]);
        assert_eq!(without, json!({"_id": "b", "title": "y"}));

        let held = || loaded(&[("a", [1., 0., 0.])]);
        let two = settings(json!({
            "default": {"source": "userProvided", "dimensions": 3},
            "other": {"source": "userProvided", "dimensions": 3}}));
        let rest = settings(json!({"default": {"source": "rest", "dimensions": 3,
            "url": "http://127.0.0.1:1/embed", "request": {}, "response": {}}}));
        let wide = settings(json!({"default": {"source": "userProvided", "dimensions": 4}}));
        let renamed = settings(json!({"elsewhere": {"source": "userProvided", "dimensions": 3}}));
        for (source, destination) in [
            (Some(&two), Some(&user)),
            (None, Some(&user)),
            (Some(&rest), Some(&user)),
            (Some(&user), None),
            (Some(&user), Some(&wide)),
            (Some(&user), Some(&renamed)),
            (Some(&user), Some(&rest)),
        ] {
            let error = plan_source_vectors(held(), false, source, destination)
                .err()
                .unwrap();
            assert!(
                error.starts_with("source vectors cannot be copied"),
                "{error}"
            );
        }
    }

    /// A record the temp accepted near the size limit must not grow when the
    /// job writes its vectors back: each component is written as the
    /// shortest number that reads back as the stored f32.
    #[cfg(feature = "vector-search")]
    #[test]
    fn carried_vectors_are_no_longer_than_the_numbers_the_temp_accepted() {
        use crate::index::settings::IndexSettings;
        use serde_json::json;
        let body =
            r#"{"_id":"a","_vectors":{"default":[0.1,0.7,-0.333,1e-7,12.5,3,0,0.30000001]}}"#;
        let sent: serde_json::Value = serde_json::from_str(body).unwrap();
        let stored: Vec<f32> = serde_json::from_value(sent["_vectors"]["default"].clone()).unwrap();
        let mut index =
            crate::vector::index::VectorIndex::new(stored.len(), usearch::ffi::MetricKind::Cos)
                .unwrap();
        index.add("a", &stored).unwrap();
        let held = index.get("a").unwrap().unwrap();
        let settings: IndexSettings = serde_json::from_value(json!({
            "embedders": {"default": {"source": "userProvided", "dimensions": stored.len()}}
        }))
        .unwrap();
        let carried = plan_source_vectors(
            Some(std::sync::Arc::new(std::sync::RwLock::new(index))),
            false,
            Some(&settings),
            Some(&settings),
        )
        .unwrap()
        .unwrap();
        let mut record = json!({"_id": "a"});
        carried.attach(&mut record).unwrap();
        let written = serde_json::to_string(&record).unwrap();
        assert!(
            written.len() <= body.len(),
            "{written} is longer than {body}"
        );
        let back: Vec<f32> = serde_json::from_value(record["_vectors"]["default"].clone()).unwrap();
        assert_eq!(back, held);
    }

    #[test]
    fn invalid_ids_are_refused_and_hex_digests_accepted() {
        assert!(valid_job_id(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        ));
        for id in ["", "..", "a/b", "committed", "with:colon"] {
            assert!(!valid_job_id(id), "{id}");
        }
    }
}
