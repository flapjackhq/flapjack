//! Engine-owned HA replacement job: start and state routes and the job itself.
//!
//! `POST /internal/ha/replace/start` on the destination's writer saves the job
//! record, opens its window and answers; it waits on nothing else. The job
//! then reads the local source index segment by segment (linear in records),
//! adds each record's vector from the source's vector index, and writes today's `replace_stage_vectors` parts and `replace_commit` row
//! through the destination's write queue, so followers, recovery and restore
//! see exactly today's rows. The registry lives in the engine crate
//! (`flapjack::index::ha_log::replace_job`), where the write worker reads it.
use super::super::{objects, AppState};
use crate::error_response::HandlerError;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    Json,
};
use flapjack::index::ha_log::{
    replace_commit::Commit,
    replace_job::{self, Begin, JobRecord, Phase},
    replace_stage::{self, Stage},
    HaLog,
};
use flapjack::types::TaskStatus;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    id: String,
    source: String,
    destination: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateQuery {
    destination: String,
}

fn conflict(message: &str) -> HandlerError {
    (StatusCode::CONFLICT, message.to_owned()).into()
}

/// Every call answers 409 unless this engine is the destination's writer.
/// A synchronous check: it waits on no lock, queue or upload.
fn writer_log<'a>(state: &'a AppState, destination: &str) -> Result<&'a Arc<HaLog>, HandlerError> {
    let log = state
        .manager
        .ha_log()
        .ok_or_else(|| HandlerError::not_found("HA log is disabled"))?;
    if log.admit(destination).is_err() {
        return Err(conflict("This engine is not the index writer"));
    }
    Ok(log)
}

/// An HA temp is read only on its writer: a follower's copy may lag. Checked
/// at start (409, nothing saved) and before each part and the commit.
fn source_writer(log: &HaLog, source: &str) -> Result<(), &'static str> {
    if log.index_context(source).is_some() && log.admit(source).is_err() {
        return Err("This engine is not the source index writer");
    }
    Ok(())
}

/// Decide this destination's jobs that await the log
/// (`IndexManager::decide_replace_jobs`). It may load the destination (and
/// so run its recovery) and reads the local log: it runs on the blocking
/// pool, never on an async worker. A failure leaves the jobs undecided for
/// the next call.
async fn decide(state: &Arc<AppState>, destination: &str) -> flapjack::Result<()> {
    let manager = Arc::clone(&state.manager);
    let name = destination.to_owned();
    tokio::task::spawn_blocking(move || manager.decide_replace_jobs(&name))
        .await
        .map_err(|error| flapjack::FlapjackError::Io(error.to_string()))?
}

/// For the routes: a job whose outcome cannot be decided yet answers 503,
/// and the next call tries again.
async fn decide_or_unavailable(
    state: &Arc<AppState>,
    destination: &str,
) -> Result<(), HandlerError> {
    decide(state, destination).await.map_err(|error| {
        tracing::warn!(destination, %error, "replacement job not yet decided");
        HandlerError::from((
            StatusCode::SERVICE_UNAVAILABLE,
            "Replacement job outcome is not yet known; repeat the request".to_owned(),
        ))
    })
}

fn describe(record: &JobRecord) -> Json<Value> {
    Json(json!({
        "id": record.id, "destination": record.destination, "source": record.source,
        "state": record.state(), "phase": record.phase, "parts": record.parts,
        "seq": record.committed_seq, "reason": record.reason,
    }))
}

pub async fn start(
    State(state): State<Arc<AppState>>,
    Json(request): Json<StartRequest>,
) -> Result<Json<Value>, HandlerError> {
    flapjack::validate_index_name(&request.destination)?;
    flapjack::validate_index_name(&request.source)?;
    if !replace_job::valid_job_id(&request.id) || request.destination == request.source {
        return Err(HandlerError::bad_request("invalid replacement job"));
    }
    let log = writer_log(&state, &request.destination)?;
    let jobs = state.manager.ha_replace_jobs();
    // Decide what the log already settles, so a repeated start answers it.
    decide_or_unavailable(&state, &request.destination).await?;
    if let Some((record, _)) = jobs.get(&request.id) {
        if record.destination != request.destination {
            decide_or_unavailable(&state, &record.destination).await?;
        }
    }
    let answer = |begin: Begin| match begin {
        Begin::Started(record) | Begin::Existing(record) => Ok(describe(&record)),
        Begin::DifferentReplacement => {
            Err(conflict("Replacement job id names a different replacement"))
        }
        Begin::Busy => Err(conflict("Another replacement job is open for this index")),
    };
    // The same id answers its job even after the source is cleaned up.
    if let Some((record, _)) = jobs.get(&request.id) {
        return answer(
            if record.destination == request.destination && record.source == request.source {
                Begin::Existing(record)
            } else {
                Begin::DifferentReplacement
            },
        );
    }
    source_writer(log, &request.source).map_err(conflict)?;
    let Some(source) = SourceIdentity::capture(&state, log, &request.source) else {
        return Err(HandlerError::not_found(
            "source index is not on this engine",
        ));
    };
    let generation = log
        .index_context(&request.destination)
        .ok_or_else(|| conflict("This engine is not the index writer"))?
        .generation();
    let begin = jobs
        .begin(
            &request.id,
            &request.destination,
            &request.source,
            replace_job::now_ms(),
        )
        .map_err(HandlerError::from)?;
    if let Begin::Started(record) = &begin {
        let job = Job {
            state: Arc::clone(&state),
            id: record.id.clone(),
            destination: record.destination.clone(),
            generation,
            source,
        };
        tokio::spawn(run(job));
    }
    answer(begin)
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<StateQuery>,
) -> Result<Json<Value>, HandlerError> {
    flapjack::validate_index_name(&query.destination)?;
    writer_log(&state, &query.destination)?;
    decide_or_unavailable(&state, &query.destination).await?;
    match state.manager.ha_replace_jobs().get(&id) {
        Some((record, _)) if record.destination == query.destination => Ok(describe(&record)),
        _ => Err(HandlerError::not_found("replacement job not found")),
    }
}

/// The source folder the job started from: the same folder (not one deleted
/// and recreated under the name) and, for an HA temp, the same live
/// registration.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceIdentity {
    name: String,
    folder: (u64, u64),
    registration: Option<uuid::Uuid>,
}

impl SourceIdentity {
    fn capture(state: &AppState, log: &HaLog, name: &str) -> Option<Self> {
        let path = state.manager.base_path.join(name);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_dir() || !path.join("meta.json").is_file() {
            return None;
        }
        #[cfg(unix)]
        let folder = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let folder = (0, 0);
        let registration = match log.index_context(name) {
            Some(context) => {
                if context.check_not_retired().is_err() || context.check_current(log).is_err() {
                    return None;
                }
                Some(context.generation())
            }
            None => None,
        };
        Some(Self {
            name: name.to_owned(),
            folder,
            registration,
        })
    }
}

struct Job {
    state: Arc<AppState>,
    id: String,
    destination: String,
    generation: uuid::Uuid,
    source: SourceIdentity,
}

impl Job {
    fn log(&self) -> Result<&Arc<HaLog>, String> {
        self.state
            .manager
            .ha_log()
            .ok_or_else(|| "HA log is disabled".to_owned())
    }

    /// Run before each part and before the commit.
    fn check(&self) -> Result<(), String> {
        let log = self.log()?;
        let destination_live = log.index_context(&self.destination).is_some_and(|context| {
            context.generation() == self.generation
                && context.check_current(log).is_ok()
                && context.check_not_retired().is_ok()
        }) && self
            .state
            .manager
            .base_path
            .join(&self.destination)
            .is_dir();
        if !destination_live {
            return Err("destination is deleted".into());
        }
        if log.admit(&self.destination).is_err() {
            return Err("this engine is no longer the writer".into());
        }
        if SourceIdentity::capture(&self.state, log, &self.source.name).as_ref()
            != Some(&self.source)
        {
            return Err("source index is gone or is not the named temp".into());
        }
        source_writer(log, &self.source.name).map_err(str::to_owned)
    }
}

/// Closes the window if the job's task stops without an outcome. The runtime
/// drops the task at a graceful stop: nothing is recorded, so the next
/// process decides the job exactly as after a kill (`failed restarted` unless
/// its commit row was applied). A panic while staging fails the job (no commit
/// row exists); a panic while committing leaves it to the log.
struct Ending {
    state: Arc<AppState>,
    id: String,
    done: bool,
}

impl Drop for Ending {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let jobs = self.state.manager.ha_replace_jobs();
        let staging = jobs
            .get(&self.id)
            .is_some_and(|(record, _)| record.phase == Phase::Staging);
        if staging && std::thread::panicking() {
            if let Err(error) = jobs.fail(&self.id, "job panicked".into(), replace_job::now_ms()) {
                tracing::error!(id = self.id, %error, "stopped replacement job not recorded");
            }
        } else {
            jobs.abandon_window(&self.id);
        }
    }
}

/// How a job stops short of a commit it can confirm.
enum Stop {
    /// No commit row of this job exists: it fails with this reason.
    Failed(String),
    /// The commit row was submitted and its outcome is not known here. The
    /// job stays `committing` until the log decides it.
    Unconfirmed(String),
}

async fn run(job: Job) {
    let mut ending = Ending {
        state: Arc::clone(&job.state),
        id: job.id.clone(),
        done: false,
    };
    let stopped = drive(&job).await.err();
    // The commit effect noted the row's sequence; the job is committed only
    // once the log holds it, which a durable wait has already confirmed.
    if let Err(error) = decide(&job.state, &job.destination).await {
        tracing::warn!(id = job.id, %error, "replacement job not yet decided");
    }
    end(&job, stopped);
    ending.done = true;
}

/// After `run`'s decision: a job with no applied commit row that stopped
/// short fails; any other job only closes its window, decided or
/// `committing` until the log decides it.
fn end(job: &Job, stopped: Option<Stop>) {
    let jobs = job.state.manager.ha_replace_jobs();
    let Some((record, _)) = jobs.get(&job.id) else {
        return;
    };
    let ended = match stopped {
        Some(Stop::Failed(reason))
            if !record.phase.is_terminal() && record.applied_seq.is_none() =>
        {
            jobs.fail(&job.id, reason, replace_job::now_ms())
        }
        Some(Stop::Failed(reason) | Stop::Unconfirmed(reason)) => {
            tracing::warn!(id = job.id, reason, "replacement commit not confirmed here");
            jobs.abandon_window(&job.id);
            Ok(record)
        }
        None => {
            jobs.abandon_window(&job.id);
            Ok(record)
        }
    };
    match ended {
        Ok(record) => tracing::info!(
            id = job.id,
            state = record.state(),
            "replacement job stopped"
        ),
        Err(error) => tracing::error!(id = job.id, %error, "replacement job end not recorded"),
    }
}

/// Bytes under `path`. A live index removes merged segment files at any
/// time, so an entry that vanishes between the listing and its size counts
/// as nothing; only `path` itself must exist.
fn folder_size(path: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let size = entry.file_type().and_then(|kind| {
            if kind.is_dir() {
                folder_size(&entry.path())
            } else if kind.is_file() {
                entry.metadata().map(|meta| meta.len())
            } else {
                Ok(0)
            }
        });
        total += match size {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            other => other?,
        };
    }
    Ok(total)
}

fn free_bytes(path: &Path) -> std::io::Result<u64> {
    #[cfg(feature = "fault-injection")]
    if let Some(bytes) = std::env::var("FLAPJACK_HA_TEST_REPLACE_JOB_FREE_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Ok(bytes);
    }
    fs2::available_space(path)
}

/// Bytes of the stages under `<destination>/replace/` that this job's part 0
/// discards: every stage folder (a failed or abandoned job's), not the
/// committed marker beside them.
fn discarded_stage_bytes(destination: &Path) -> std::io::Result<u64> {
    let root = destination.join("replace");
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut total = 0;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            total += folder_size(&entry.path())?;
        }
    }
    Ok(total)
}

/// The commit rebuilds the destination beside its staged copy of the source:
/// refuse to start without three times the source's size free, counting as
/// free the leftover stage that this job's part 0 removes first.
fn disk_check(base: &Path, source: &Path, destination: &Path) -> Result<(), String> {
    let size = folder_size(source).map_err(|error| format!("source size unknown: {error}"))?;
    let leftover = discarded_stage_bytes(destination)
        .map_err(|error| format!("leftover stage size unknown: {error}"))?;
    let free = free_bytes(base).map_err(|error| format!("free disk unknown: {error}"))?;
    if free.saturating_add(leftover) < size.saturating_mul(3) {
        return Err(format!(
            "writer has {free} bytes free and a {leftover}-byte leftover stage, less than three times the source's {size}"
        ));
    }
    Ok(())
}

/// Test seam: hold the job before staging part `part` (from part 1 on).
#[cfg(feature = "fault-injection")]
async fn part_gate(part: u64) {
    if part == 0 {
        return;
    }
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE") else {
        return;
    };
    let path = PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return;
    }
    let _ = std::fs::write(path.with_extension("reached"), part.to_string());
    while !path.with_extension("release").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(not(feature = "fault-injection"))]
async fn part_gate(_part: u64) {}

/// Stage the source as parts of this job's id, then commit. `Ok` once the
/// commit row is durable; the log decides the outcome (`run`).
async fn drive(job: &Job) -> Result<(), Stop> {
    let state = &job.state;
    let base: PathBuf = state.manager.base_path.clone();
    let source_path = base.join(&job.source.name);
    let destination_path = base.join(&job.destination);
    tokio::task::spawn_blocking(move || disk_check(&base, &source_path, &destination_path))
        .await
        .map_err(|error| Stop::Failed(error.to_string()))?
        .map_err(Stop::Failed)?;
    job.check().map_err(Stop::Failed)?;
    let manager = Arc::clone(&state.manager);
    let name = job.source.name.clone();
    let source = tokio::task::spawn_blocking(move || manager.get_or_load(&name))
        .await
        .map_err(|error| Stop::Failed(error.to_string()))?
        .map_err(|error| Stop::Failed(format!("source index is gone: {error}")))?;
    // Before anything is staged: how the job carries the source's vectors,
    // or a failure naming them. Never commit records without their vectors.
    #[cfg(feature = "vector-search")]
    let vectors = state
        .manager
        .ha_replace_source_vectors(&job.source.name, &job.destination)
        .map_err(Stop::Failed)?;

    // One reader thread walks the source's segments; this task stages.
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Result<Vec<Value>, String>>(2);
    let reader = tokio::task::spawn_blocking(move || {
        let mut part = Vec::new();
        let mut bytes = 2usize; // "[]"
        #[allow(unused_mut)]
        let mut failure: Option<String> = None;
        let walked = replace_stage::read_local_records(&source, |record| {
            #[cfg(feature = "vector-search")]
            let mut record = record;
            #[cfg(feature = "vector-search")]
            if let Some(vectors) = &vectors {
                if let Err(error) = vectors.attach(&mut record) {
                    failure = Some(error);
                    return false;
                }
            }
            let size = serde_json::to_vec(&record).map(|v| v.len()).unwrap_or(0) + 1;
            if !part.is_empty()
                && (part.len() >= replace_stage::MAX_RECORDS
                    || bytes + size > replace_stage::MAX_RECORDS_BYTES)
            {
                if sender.blocking_send(Ok(std::mem::take(&mut part))).is_err() {
                    return false;
                }
                bytes = 2;
            }
            bytes += size;
            part.push(record);
            true
        });
        match (walked, failure) {
            (_, Some(error)) => {
                let _ = sender.blocking_send(Err(error));
                false
            }
            // An empty source still stages one empty part: a commit needs one.
            (Ok(true), None) => sender.blocking_send(Ok(part)).is_ok(),
            (Ok(false), None) => false,
            (Err(error), None) => {
                let _ = sender.blocking_send(Err(format!("source read failed: {error}")));
                false
            }
        }
    });

    let jobs = state.manager.ha_replace_jobs();
    let mut number = 0u64;
    while let Some(records) = receiver.recv().await {
        let records = records.map_err(Stop::Failed)?;
        part_gate(number).await;
        job.check().map_err(Stop::Failed)?;
        for (position, record) in records.iter().enumerate() {
            let document = flapjack::types::Document::from_json(record)
                .map_err(|error| Stop::Failed(format!("source record invalid: {error}")))?;
            objects::validate_prepared_document(state, &job.destination, &document, Some(position))
                .map_err(|error| Stop::Failed(format!("source record refused: {error}")))?;
        }
        // Stage admission resolves each record's `_vectors` (`resolve_vectors`).
        let payload = Stage {
            id: job.id.clone(),
            part: number,
            vectors: vec![None; records.len()],
            records,
        };
        payload
            .validate_limits()
            .map_err(|error| Stop::Failed(error.to_string()))?;
        let payload =
            serde_json::to_value(payload).map_err(|error| Stop::Failed(error.to_string()))?;
        submit(job, "replace_stage_vectors", payload)
            .await
            .map_err(|stop| match stop {
                Stop::Unconfirmed(reason) => Stop::Failed(reason),
                failed => failed,
            })?;
        number += 1;
        jobs.record_parts(&job.id, number);
    }
    if !reader
        .await
        .map_err(|error| Stop::Failed(error.to_string()))?
    {
        return Err(Stop::Failed("source read stopped".into()));
    }
    jobs.mark_committing(&job.id);
    job.check().map_err(Stop::Failed)?;
    let commit = serde_json::to_value(Commit {
        id: job.id.clone(),
        parts: number,
    })
    .map_err(|error| Stop::Failed(error.to_string()))?;
    // From here only an unnumbered refusal fails the job; otherwise the log
    // decides it.
    submit(job, "replace_commit", commit).await
}

/// Enqueue one row on the destination's serial worker, wait until it is
/// durable in the object store, then confirm the remote tail. An ambiguous
/// wait never resubmits: it waits again on the same task while this engine
/// is still the writer. `Stop::Failed` only when the worker refused the row
/// before numbering it (or it was never queued).
async fn submit(job: &Job, operation: &str, payload: Value) -> Result<(), Stop> {
    let state = &job.state;
    let log = job.log().map_err(Stop::Failed)?;
    let context = log
        .index_context(&job.destination)
        .filter(|context| context.generation() == job.generation)
        .ok_or_else(|| Stop::Failed("destination is deleted".into()))?;
    {
        let _pin = context
            .pin(&state.manager, log)
            .map_err(|error| Stop::Failed(format!("writer changed: {error}")))?;
    }
    let task = state
        .manager
        .enqueue_ha_accepted_metadata(&job.destination, operation, payload, job.generation)
        .await
        .map_err(|error| Stop::Failed(format!("{operation} refused: {error}")))?;
    // The worker marks a task failed only before it numbers the row; after
    // numbering an error leaves the task uncertain, never failed.
    let refused = || match state.manager.get_task(&task.id).map(|t| t.status) {
        Ok(TaskStatus::Failed(message)) => Some(format!("{operation} failed: {message}")),
        _ => None,
    };
    loop {
        match state.manager.wait_for_write_durable(&task.id).await {
            Ok(()) => break,
            Err(flapjack::FlapjackError::WriteAckTimeout) => {
                if let Some(reason) = refused() {
                    return Err(Stop::Failed(reason));
                }
                if context.generation() != job.generation
                    || context.check_current(log).is_err()
                    || log.admit(&job.destination).is_err()
                {
                    return Err(Stop::Unconfirmed(
                        "this engine is no longer the writer".into(),
                    ));
                }
                if let Err(error) = state.manager.get_task(&task.id) {
                    return Err(Stop::Unconfirmed(format!("{operation} lost: {error}")));
                }
            }
            Err(error) => {
                return Err(match refused() {
                    Some(reason) => Stop::Failed(reason),
                    None => Stop::Unconfirmed(format!("{operation} not confirmed: {error}")),
                })
            }
        }
    }
    log.confirm_replacement_tail(&job.destination, job.generation)
        .await
        .map_err(|error| Stop::Unconfirmed(format!("replacement end check failed: {error}")))
}

#[cfg(test)]
#[path = "geo_legacy_copy_tests.rs"]
mod geo_legacy_copy_tests;
