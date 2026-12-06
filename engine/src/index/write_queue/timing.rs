//! Request-to-task-finish diagnostics. Terminal task entries retain no timing.
use std::{
    cell::{Cell, RefCell},
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const SLOW_WRITE_THRESHOLD: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WriteTiming {
    pub batch_started_at: Option<Instant>,
    pub writer_reopen: Duration,
    pub oplog_sync: Duration,
    pub commit: Duration,
    pub publication: Duration,
    pub reader_reload: Duration,
    pub indexing: Option<Duration>,
    pub ha_reader_refresh: bool,
}

tokio::task_local! {
    pub(super) static BATCH_TIMING: Cell<WriteTiming>;
    static REQUEST: RequestFrame;
}

#[derive(Debug)]
struct RequestContext {
    started: Instant,
    threshold: Duration,
    bytes: Option<u64>,
    client_gone: AtomicBool,
}

struct RequestFrame {
    started: Instant,
    threshold: Duration,
    bytes: Option<u64>,
    context: RefCell<Option<Arc<RequestContext>>>,
    returned: Cell<bool>,
    admission_started: Cell<Option<Instant>>,
    admitted_tasks: Cell<usize>,
}
impl Drop for RequestFrame {
    fn drop(&mut self) {
        if !self.returned.get() {
            if let Some(context) = self.context.get_mut() {
                context.client_gone.store(true, Ordering::Release);
            }
        }
    }
}

/// The frame is stack-only until a document task is admitted. Its drop records
/// cancellation; it neither spawns a waiter nor retains a completed task.
pub async fn scope_request<T>(
    started: Instant,
    bytes: Option<u64>,
    threshold: Duration,
    work: impl Future<Output = T>,
) -> T {
    REQUEST
        .scope(
            RequestFrame {
                started,
                bytes,
                threshold,
                context: RefCell::new(None),
                returned: Cell::new(false),
                admission_started: Cell::new(None),
                admitted_tasks: Cell::new(0),
            },
            async {
                let response = work.await;
                REQUEST.with(|frame| frame.returned.set(true));
                response
            },
        )
        .await
}

#[derive(Debug)]
struct ActiveTask {
    request: Arc<RequestContext>,
    admitted: Instant,
    before_task: Duration,
    numbering_preparation: Duration,
    numbering_sync: Duration,
    id: String,
    numeric: i64,
    index: String,
    count: usize,
}

/// Aliases share one in-flight payload. Taking it frees its data even if a caller
/// still holds an old enqueued TaskInfo clone; terminal map entries hold None.
#[derive(Debug)]
pub struct TaskTiming(Mutex<Option<ActiveTask>>);

pub(crate) fn admission_started() {
    let _ = REQUEST.try_with(|frame| frame.admission_started.set(Some(Instant::now())));
}

pub(crate) fn admitted(
    index: &str,
    id: &str,
    numeric: i64,
    count: usize,
) -> Option<Arc<TaskTiming>> {
    REQUEST
        .try_with(|frame| {
            let mut slot = frame.context.borrow_mut();
            let request = Arc::clone(slot.get_or_insert_with(|| {
                Arc::new(RequestContext {
                    started: frame.started,
                    threshold: frame.threshold,
                    bytes: frame.bytes,
                    client_gone: AtomicBool::new(false),
                })
            }));
            let admitted = Instant::now();
            let before_task = if frame.admitted_tasks.get() == 0 {
                Duration::ZERO
            } else {
                frame
                    .admission_started
                    .get()
                    .unwrap_or(admitted)
                    .saturating_duration_since(frame.started)
            };
            frame.admitted_tasks.set(frame.admitted_tasks.get() + 1);
            Arc::new(TaskTiming(Mutex::new(Some(ActiveTask {
                request,
                admitted,
                before_task,
                numbering_preparation: Duration::ZERO,
                numbering_sync: Duration::ZERO,
                id: id.into(),
                numeric,
                index: index.into(),
                count,
            }))))
        })
        .ok()
}

#[cfg(any(test, feature = "s3-snapshots"))]
impl TaskTiming {
    pub(super) fn numbered(
        &self,
        preparation_started: Instant,
        preparation_elapsed: Duration,
        sync: Duration,
    ) {
        if let Some(active) = self.0.lock().unwrap().as_mut() {
            // A task can join a group after preparation started: only its own
            // overlap belongs to its request-to-finish timeline.
            let end = preparation_started + preparation_elapsed;
            active.numbering_preparation =
                end.saturating_duration_since(preparation_started.max(active.admitted));
            active.numbering_sync = sync;
        }
    }
}

/// Held by the publishing batch until completion work finishes or aborts.
/// Terminal task entries retain none; successful HA publication precedes Drop.
pub(super) struct Completed {
    active: ActiveTask,
    batch: WriteTiming,
    finished: Instant,
    status: &'static str,
}
impl Drop for Completed {
    fn drop(&mut self) {
        emit(&self.active, self.batch, self.finished, self.status);
    }
}

pub(super) fn finish(timing: Option<Arc<TaskTiming>>, status: &'static str) -> Option<Completed> {
    let timing = timing?;
    let active = timing.0.lock().unwrap().take()?;
    let finished = Instant::now();
    if finished.saturating_duration_since(active.request.started) <= active.request.threshold {
        return None;
    }
    Some(Completed {
        active,
        batch: BATCH_TIMING.try_with(Cell::get).unwrap_or_default(),
        finished,
        status,
    })
}

fn parts(
    active: &ActiveTask,
    timing: WriteTiming,
    finished: Instant,
) -> (Option<Duration>, Duration, bool) {
    let queue = timing
        .batch_started_at
        .filter(|at| *at >= active.admitted && *at <= finished)
        .map(|at| {
            at.duration_since(active.admitted)
                .saturating_sub(active.numbering_preparation + active.numbering_sync)
        });
    let total = finished.saturating_duration_since(active.request.started);
    let measured = active
        .admitted
        .saturating_duration_since(active.request.started)
        + queue.unwrap_or_default()
        + active.numbering_preparation
        + active.numbering_sync
        + timing.writer_reopen
        + timing.oplog_sync
        + timing.indexing.unwrap_or_default()
        + timing.commit
        + timing.publication
        + timing.reader_reload;
    (queue, total.saturating_sub(measured), measured > total)
}
fn emit(active: &ActiveTask, timing: WriteTiming, finished: Instant, status: &'static str) {
    let (queue, unattributed, overlap) = parts(active, timing, finished);
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    tracing::info!(
        task_id=%active.id, task_numeric_id=active.numeric, index=%active.index,
        record_count=active.count, request_bytes=active.request.bytes,
        client_gone=active.request.client_gone.load(Ordering::Acquire), task_status=status,
        phase_scope="request_to_task_finish", phase_snapshot_complete=queue.is_some(), overlap,
        total_ms=ms(finished.saturating_duration_since(active.request.started)),
        before_task_ms=ms(active.before_task),
        admission_ms=ms(active.admitted.saturating_duration_since(active.request.started).saturating_sub(active.before_task)),
        queue_wait_ms=queue.map(ms), numbering_preparation_ms=ms(active.numbering_preparation),
        writer_reopen_ms=ms(timing.writer_reopen), oplog_sync_ms=ms(timing.oplog_sync + active.numbering_sync),
        indexing_ms=timing.indexing.map(ms),
        commit_ms=ms(timing.commit), publication_ms=ms(timing.publication),
        reader_reload_ms=(!timing.ha_reader_refresh).then(|| ms(timing.reader_reload)),
        ha_reader_refresh_ms=timing.ha_reader_refresh.then(|| ms(timing.reader_reload)),
        unattributed_ms=ms(unattributed), "Slow document write"
    );
}

pub(super) fn observe(phase: &str, elapsed: Duration) {
    if !matches!(
        phase,
        super::PHASE_OPLOG_APPEND | super::PHASE_READER_RELOAD | "prepare_batch"
    ) {
        return;
    }
    let _ = BATCH_TIMING.try_with(|slot| {
        let mut timing = slot.get();
        match phase {
            super::PHASE_OPLOG_APPEND => timing.oplog_sync += elapsed,
            super::PHASE_READER_RELOAD => timing.reader_reload += elapsed,
            "prepare_batch" => {
                timing.indexing = Some(timing.indexing.unwrap_or_default() + elapsed)
            }
            _ => return,
        }
        slot.set(timing);
    });
}
pub(super) fn record_publication(started: Instant) {
    let _ = BATCH_TIMING.try_with(|slot| {
        let mut timing = slot.get();
        timing.publication = started.elapsed().saturating_sub(timing.reader_reload);
        slot.set(timing);
    });
}
pub(super) struct CommitTimer(pub Instant);
impl Drop for CommitTimer {
    fn drop(&mut self) {
        let _ = BATCH_TIMING.try_with(|slot| {
            let mut t = slot.get();
            t.commit += self.0.elapsed();
            slot.set(t);
        });
    }
}
pub(super) struct ReopenTimer(pub Instant);
impl Drop for ReopenTimer {
    fn drop(&mut self) {
        let _ = BATCH_TIMING.try_with(|slot| {
            let mut t = slot.get();
            t.writer_reopen += self.0.elapsed();
            slot.set(t);
        });
    }
}
#[cfg(feature = "s3-snapshots")]
pub(super) struct NativePublicationTimer(pub Instant);
#[cfg(feature = "s3-snapshots")]
impl Drop for NativePublicationTimer {
    fn drop(&mut self) {
        let _ = BATCH_TIMING.try_with(|slot| {
            let mut t = slot.get();
            t.publication += self.0.elapsed().saturating_sub(t.commit + t.reader_reload);
            slot.set(t);
        });
    }
}
#[cfg(feature = "s3-snapshots")]
pub(super) struct ReloadTimer(pub Option<Instant>);
#[cfg(feature = "s3-snapshots")]
impl Drop for ReloadTimer {
    fn drop(&mut self) {
        if let Some(started) = self.0 {
            let _ = BATCH_TIMING.try_with(|slot| {
                let mut t = slot.get();
                t.reader_reload += started.elapsed();
                t.ha_reader_refresh = true;
                slot.set(t);
            });
        }
    }
}

#[cfg(test)]
#[path = "timing_tests.rs"]
pub(crate) mod tests;
