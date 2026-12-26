//! Bounded checkpoint capture; no writer close, upload, or merge wait in the hold.
use super::*;
use crate::index::snapshot::{HaSnapshotStage, SnapshotStageStats};
use std::future::Future;
use std::time::Instant;
use tokio::sync::OwnedMutexGuard;

#[derive(Clone, Default)]
pub(super) struct ConfirmedPosition {
    cursor: Cursor,
    pub(super) leadership: Leadership,
}

#[derive(Default)]
pub(super) struct SnapshotFailures {
    consecutive: u64,
    since: Option<Instant>,
}

pub struct SnapshotMetrics {
    pub wait_ms: f64,
    pub hold_ms: f64,
    pub stage: SnapshotStageStats,
    pub step: &'static str,
}

impl Default for SnapshotMetrics {
    fn default() -> Self {
        Self {
            wait_ms: 0.0,
            hold_ms: 0.0,
            stage: Default::default(),
            step: "precheck",
        }
    }
}

pub struct SnapshotCapture {
    pub note: SnapshotNote,
    pub contents_seq: u64,
    pub stage: HaSnapshotStage,
    pub writer: bool,
    pub guard: OwnedMutexGuard<()>,
}

impl IndexUpload {
    pub(super) fn prune_confirmed(&self, applied: u64) {
        let mut positions = self.last_confirmed.lock().unwrap();
        while positions.len() > 1 && positions[1].cursor.source_seq <= applied {
            positions.pop_front();
        }
    }

    pub(super) fn snapshot_give_ups(&self) -> u64 {
        self.snapshot_failures.lock().unwrap().consecutive
    }

    /// Both coordinates come from the same durably saved journal value.
    pub(super) fn record_confirmed(&self, journal: &Journal) {
        let mut positions = self.last_confirmed.lock().unwrap();
        if positions.back().is_some_and(|last| {
            last.cursor.slot > journal.cursor.slot
                || last.cursor.source_seq > journal.cursor.source_seq
        }) {
            positions.clear();
        }
        // A promotion can change the log slot without changing source_seq.
        // Keep the newest such boundary, with its own matching leadership.
        if positions
            .back()
            .is_some_and(|last| last.cursor.source_seq == journal.cursor.source_seq)
        {
            positions.pop_back();
        }
        positions.push_back(ConfirmedPosition {
            cursor: journal.cursor.clone(),
            leadership: journal.leadership.clone(),
        });
        drop(positions);
        self.confirmed
            .store(journal.cursor.source_seq, Ordering::Release);
        let applied = if self.config.pipeline_enabled() {
            self.applied.load(Ordering::Acquire)
        } else {
            journal.cursor.source_seq
        };
        self.prune_confirmed(applied);
        self.probe_progress.notify_waiters();
    }
}

fn unavailable(context: &HaIndexContext, step: &str) -> FlapjackError {
    FlapjackError::IndexPaused(format!(
        "{}: snapshot {step}",
        context.registration().tenant_id
    ))
}

fn current(context: &HaIndexContext, log: &HaLog) -> Result<()> {
    if context.stopped()
        || context.upload.retired.load(Ordering::Acquire)
        || context.check_current(log).is_err()
    {
        return Err(unavailable(context, "registration changed"));
    }
    Ok(())
}

async fn wait<T>(
    log: &HaLog,
    context: &HaIndexContext,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    tokio::pin!(future);
    loop {
        current(context, log)?;
        tokio::select! {
            result = &mut future => return result,
            _ = tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + Duration::from_millis(50))) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(unavailable(context, "wait deadline"));
                }
            }
        }
    }
}

async fn prepare_retry_owner(
    log: &HaLog,
    manager: &Arc<IndexManager>,
    context: &HaIndexContext,
    owner: Option<task_numbers::retry_results::ProjectionOwner>,
    source: PathBuf,
) -> Result<Option<task_numbers::retry_results::ProjectionOwner>> {
    if HaSnapshotStage::retry_enabled() {
        return Ok(owner);
    }
    let Some(owner) = owner else {
        return Ok(None);
    };
    let pin = context.pin(manager, log)?;
    let oplog = manager.get_or_create_oplog_result(&context.registration().tenant_id)?;
    // Keep both owners in actual IO if the lifecycle/deadline waiter cancels.
    wait(log, context, async move {
        tokio::task::spawn_blocking(move || {
            let _pin = pin;
            HaSnapshotStage::prepare_retry_owner(owner, &oplog, &source)
        })
        .await
        .map_err(|error| invalid(error.to_string()))?
    })
    .await
}

fn checked_index(
    manager: &IndexManager,
    context: &HaIndexContext,
    oplog: &Arc<crate::index::oplog::OpLog>,
    writer: bool,
) -> Result<(Arc<crate::index::Index>, u64)> {
    let tenant = context.registration().tenant_id;
    let index = manager
        .loaded
        .get(&tenant)
        .map(|index| Arc::clone(&index))
        .ok_or_else(|| unavailable(context, "index unloaded"))?;
    if manager
        .get_oplog(&tenant)
        .is_none_or(|current| !Arc::ptr_eq(&current, oplog))
        || oplog.recovery_required()
    {
        return Err(unavailable(context, "oplog owner or recovery changed"));
    }
    let contents = oplog.committed_seq()?.unwrap_or(0);
    if oplog.current_seq() != contents && !(writer && context.config().pipeline_enabled()) {
        return Err(unavailable(context, "uncommitted local rows"));
    }
    Ok((index, contents))
}

impl HaLog {
    pub async fn capture_snapshot_context(
        &self,
        manager: &Arc<IndexManager>,
        context: &HaIndexContext,
        metrics: &mut SnapshotMetrics,
    ) -> Result<SnapshotCapture> {
        current(context, self)?;
        let upload = &context.upload;
        if !upload.ready.load(Ordering::Acquire) || upload.held.lock().unwrap().is_some() {
            return Err(unavailable(context, "index not ready"));
        }
        let tenant = context.registration().tenant_id;
        manager.get_or_load(&tenant)?;
        let guard = Arc::clone(&upload.snapshot_capture)
            .try_lock_owned()
            .map_err(|_| FlapjackError::SnapshotAlreadyRunning)?;
        let retry_source = manager.base_path.join(&tenant);
        let retry_wait = Instant::now();
        // Acquire before native/apply guards; keep ownership in blocking IO.
        let projection_owner = if HaSnapshotStage::retry_history(&retry_source)? {
            HaSnapshotStage::retry_result(
                wait(
                    self,
                    context,
                    task_numbers::retry_results::ProjectionOwner::acquire(&retry_source),
                )
                .await
                .map(Some),
                None,
            )?
        } else {
            None
        };
        let projection_owner = HaSnapshotStage::retry_result(
            prepare_retry_owner(self, manager, context, projection_owner, retry_source).await,
            None,
        )?;
        metrics.wait_ms += retry_wait.elapsed().as_secs_f64() * 1000.0;
        let hold = Duration::from_millis(
            std::env::var("FLAPJACK_HA_SNAPSHOT_HOLD_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|value| *value > 0)
                .unwrap_or(2000),
        );
        loop {
            metrics.step = "permit wait";
            let wait_started = Instant::now();
            let writer = upload.writable.load(Ordering::Acquire);
            let (apply, oplog, permit, pin, hold_started) = if writer {
                let oplog = {
                    let _pin = context
                        .pin(manager, self)
                        .map_err(|_| unavailable(context, "publication pin"))?;
                    manager.get_or_create_oplog_result(&tenant)?
                };
                let result = wait(self, context, oplog.acquire_snapshot()).await;
                metrics.wait_ms += wait_started.elapsed().as_secs_f64() * 1000.0;
                let permit = result?;
                let hold_started = Instant::now();
                let pin = context.pin(manager, self).map_err(|_| {
                    metrics.hold_ms = hold_started.elapsed().as_secs_f64() * 1000.0;
                    unavailable(context, "publication pin")
                })?;
                (None, oplog, permit, pin, hold_started)
            } else {
                let result = wait(self, context, async {
                    Ok(Arc::clone(&upload.apply_gate).lock_owned().await)
                })
                .await;
                metrics.wait_ms += wait_started.elapsed().as_secs_f64() * 1000.0;
                let apply = result?;
                let hold_started = Instant::now();
                if upload.writable.load(Ordering::Acquire) {
                    drop(apply);
                    continue;
                }
                let pin = context.pin(manager, self).map_err(|_| {
                    metrics.hold_ms = hold_started.elapsed().as_secs_f64() * 1000.0;
                    unavailable(context, "publication pin")
                })?;
                let oplog = manager
                    .get_or_create_oplog_result(&tenant)
                    .inspect_err(|_| {
                        metrics.hold_ms = hold_started.elapsed().as_secs_f64() * 1000.0;
                    })?;
                let permit = tokio::time::timeout(
                    hold.saturating_sub(hold_started.elapsed()),
                    oplog.acquire_snapshot(),
                )
                .await
                .map_err(|_| unavailable(context, "follower permit deadline"))
                .and_then(|result| result)
                .inspect_err(|_| {
                    metrics.hold_ms = hold_started.elapsed().as_secs_f64() * 1000.0;
                })?;
                (Some(apply), oplog, permit, pin, hold_started)
            };
            metrics.step = "checkpoint";
            let prepared = async {
                let (index, contents) = checked_index(manager, context, &oplog, writer)?;
                let note = if writer {
                    if upload.held.lock().unwrap().is_some() {
                        return Err(unavailable(context, "writer held"));
                    }
                    let positions = upload.last_confirmed.lock().unwrap();
                    let position = positions
                        .iter()
                        .rev()
                        .find(|position| position.cursor.source_seq <= contents)
                        .ok_or_else(|| {
                            unavailable(context, "no confirmed position at or below contents")
                        })?;
                    SnapshotNote {
                        format: 1,
                        tenant_id: tenant.clone(),
                        index_identity: context.registration().identity,
                        cursor: position.cursor.clone(),
                        floor: 0,
                        snapshot_key: String::new(),
                        snapshot_sha256: String::new(),
                        promotion_number: position.leadership.promotion_number,
                        writer_id: position.leadership.writer_id.clone(),
                    }
                } else {
                    tokio::time::timeout(
                        hold.saturating_sub(hold_started.elapsed()),
                        self.checkpoint(manager, &tenant),
                    )
                    .await
                    .map_err(|_| unavailable(context, "follower checkpoint deadline"))?
                    .map_err(|error| {
                        unavailable(context, &format!("follower checkpoint: {error}"))
                    })?
                };
                Ok::<_, FlapjackError>((index, note, contents))
            }
            .await;
            let (index, note, contents) = match prepared {
                Ok(value) => value,
                Err(error) => {
                    metrics.hold_ms = hold_started.elapsed().as_secs_f64() * 1000.0;
                    return Err(error);
                }
            };
            metrics.step = "staging";
            let stage_note = note.clone();
            let deadline = hold_started + hold;
            let result = tokio::task::spawn_blocking(move || {
                let guards = (apply, permit, pin);
                #[cfg(all(test, feature = "s3-snapshots"))]
                retry_projection_capture_tests::checkpoint(
                    index.path(),
                    retry_projection_capture_tests::Point::NativeHold,
                );
                let result = crate::index::snapshot::stage_ha_commit(
                    &index,
                    &stage_note,
                    contents,
                    deadline,
                );
                drop(guards);
                let hold_ms = hold_started.elapsed().as_secs_f64() * 1000.0;
                // Task proof at/below contents is immutable. A concurrent trim
                // may omit older proof, never certify a row outside this tree.
                // SQLite scan/serialization run without the write/apply hold.
                #[cfg(all(test, feature = "s3-snapshots"))]
                retry_projection_capture_tests::checkpoint(
                    index.path(),
                    retry_projection_capture_tests::Point::BeforeExport,
                );
                let result = result.and_then(|mut stage| {
                    stage.capture_tasks(index.path(), contents)?;
                    if let Some(owner) = projection_owner.as_ref() {
                        stage.capture_retry_owned(&oplog, contents, owner)?;
                    } else if HaSnapshotStage::retry_enabled() {
                        stage.capture_retry(index.path(), &oplog, contents)?;
                    }
                    Ok(stage)
                });
                (result, hold_ms)
            })
            .await;
            // A normal capture reports the blocking owner's actual release,
            // excluding async scheduling after every client-blocking guard drops.
            metrics.hold_ms = result.as_ref().map_or_else(
                |_| hold_started.elapsed().as_secs_f64() * 1000.0,
                |(_, elapsed)| *elapsed,
            );
            let (staged, _) =
                result.map_err(|error| unavailable(context, &format!("staging task: {error}")))?;
            let stage =
                staged.map_err(|error| unavailable(context, &format!("staging: {error}")))?;
            metrics.stage = stage.stats();
            metrics.step = "lifecycle";
            current(context, self)?;
            metrics.step = "free space";
            if fs2::available_space(&manager.base_path)?
                < metrics
                    .stage
                    .apparent_bytes
                    .saturating_add(1024 * 1024 * 1024)
            {
                return Err(unavailable(context, "insufficient archive space"));
            }
            return Ok(SnapshotCapture {
                note,
                contents_seq: contents,
                stage,
                writer,
                guard,
            });
        }
    }

    pub async fn wait_snapshot_publish(
        &self,
        context: &HaIndexContext,
        contents: u64,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            // Lifecycle was checked after capture; confirmation outranks later fencing.
            if context
                .upload
                .last_confirmed
                .lock()
                .unwrap()
                .back()
                .is_some_and(|position| position.cursor.source_seq >= contents)
            {
                return Ok(());
            }
            current(context, self)?;
            if context.upload.held.lock().unwrap().is_some()
                || tokio::time::Instant::now() >= deadline
            {
                return Err(unavailable(context, "rows not confirmed"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn finish_snapshot_attempt(
        &self,
        context: &HaIndexContext,
        metrics: &SnapshotMetrics,
        result: &Result<serde_json::Value>,
    ) {
        let mut failures = context.upload.snapshot_failures.lock().unwrap();
        let outcome = match result {
            Ok(_) => {
                *failures = SnapshotFailures::default();
                "done"
            }
            Err(FlapjackError::SnapshotAlreadyRunning) => "already running",
            Err(_) => {
                failures.consecutive += 1;
                let since = *failures.since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_secs(30 * 60) {
                    tracing::error!(
                        tenant = context.registration().tenant_id,
                        consecutive = failures.consecutive,
                        "HA snapshot give-ups have continued for thirty minutes"
                    );
                }
                "gave up"
            }
        };
        tracing::info!(tenant = context.registration().tenant_id, wait_ms = metrics.wait_ms, hold_ms = metrics.hold_ms,
            bytes_copied = metrics.stage.bytes_copied, files_linked = metrics.stage.files_linked,
            step = metrics.step, outcome, error = ?result.as_ref().err(), "HA snapshot attempt");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[derive(Clone)]
    struct LogBytes(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for LogBytes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn thirty_minute_giveups_log_an_error_and_collisions_do_not_count() {
        let cfg = super::super::tests::config("http://127.0.0.1:9");
        let upload = Arc::new(super::super::tests::pending_upload(&cfg));
        let log = super::super::tests::membership_log(cfg, Arc::clone(&upload));
        let context = log.index_context("docs").unwrap();
        *upload.snapshot_failures.lock().unwrap() = SnapshotFailures {
            consecutive: 2,
            since: Some(Instant::now() - Duration::from_secs(1801)),
        };
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&bytes);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || LogBytes(Arc::clone(&sink)))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            log.finish_snapshot_attempt(
                &context,
                &SnapshotMetrics::default(),
                &Err(FlapjackError::IndexPaused("fixture".into())),
            );
        });
        let text = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("ERROR") && text.contains("thirty minutes"),
            "{text}"
        );
        assert_eq!(upload.snapshot_give_ups(), 3);
        log.finish_snapshot_attempt(
            &context,
            &SnapshotMetrics::default(),
            &Err(FlapjackError::SnapshotAlreadyRunning),
        );
        assert_eq!(upload.snapshot_give_ups(), 3);
        log.finish_snapshot_attempt(
            &context,
            &SnapshotMetrics::default(),
            &Ok(serde_json::json!({})),
        );
        assert_eq!(upload.snapshot_give_ups(), 0);
    }
}

#[cfg(all(test, feature = "s3-snapshots"))]
#[path = "retry_projection_capture_tests.rs"]
pub(crate) mod retry_projection_capture_tests;

#[cfg(all(test, feature = "s3-snapshots"))]
#[path = "../snapshot/retry_off_retirement_tests.rs"]
mod retry_off_retirement_tests;
