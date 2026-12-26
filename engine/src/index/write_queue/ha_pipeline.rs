//! One channel owner numbers whole tasks; an owned thread applies final rows.
//! Completion joins both stages. Nothing in this slice acknowledges before APPLY.
use super::*;
use crate::error::{FlapjackError, Result};
use crate::index::ha_log::{task_numbers::frame_client_operations, HaIndexContext};
use crate::index::oplog::{OpLog, OpLogEntry, OpLogOperation};
use futures::FutureExt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const CANCELLED_REASON: &str = "HA pipeline cancelled";

const GROUP_BYTES: usize = 8 * 1024 * 1024;
const GROUP_OPERATIONS: usize = 32;
// One bounded group of unapplied rows; a single larger task is never split.
const UNAPPLIED_BYTES: usize = GROUP_BYTES;

struct Shared {
    context: HaIndexContext,
    oplog: Arc<OpLog>,
    admission_store: Arc<WriteAdmissionStore>,
    tasks: Arc<dashmap::DashMap<String, TaskInfo>>,
    cancellation: WriteQueueCancellation,
    applied: AtomicU64,
    bytes: AtomicUsize,
    #[cfg(any(test, feature = "fault-injection"))]
    pending_tasks: AtomicUsize,
    failure: Mutex<Option<FlapjackError>>,
    writer_closed: AtomicBool,
}

impl Shared {
    fn check(&self) -> Result<()> {
        if let Some(error) = self
            .failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(error);
        }
        self.context.pipeline_check()?;
        if self.cancellation.is_cancelled() {
            return Err(cancelled_error());
        }
        Ok(())
    }

    fn fail(&self, error: FlapjackError) -> FlapjackError {
        if !self.cancellation_without_numbered_work(&error) {
            self.context.fail_pipeline(&error);
        }
        let mut failure = self.failure.lock().unwrap_or_else(|e| e.into_inner());
        let error = failure.get_or_insert(error).clone();
        drop(failure);
        error
    }

    // A no-row cancellation can race with the other stage settling a certain
    // refusal. Record failure now; decide its hold when that stage stops.
    // Numbered work and non-cancellation errors still hold immediately.
    fn cancellation_without_numbered_work(&self, error: &FlapjackError) -> bool {
        matches!(error, FlapjackError::IndexPaused(reason) if reason == CANCELLED_REASON)
            && self.cancellation.is_cancelled()
            && self.context.pipeline_check().is_ok()
            && !self.oplog.recovery_required()
            && self.bytes.load(Ordering::Acquire) == 0
            && self.oplog.current_seq() == self.applied.load(Ordering::Acquire)
    }

    // Inspect stop-only evidence, including unnumbered replay tasks without an
    // admission record. Unreadable evidence or unfinished work stays fail-closed.
    fn idle_cancellation(&self, error: &FlapjackError) -> bool {
        let tenant = self.context.registration().tenant_id;
        self.cancellation_without_numbered_work(error)
            && self
                .admission_store
                .load_records()
                .is_ok_and(|records| records.is_empty())
            && !self.tasks.iter().any(|task| {
                let owned = task.ha_registration_generation == Some(self.context.generation())
                    || (task.ha_registration_generation.is_none()
                        && crate::IndexManager::tenant_id_from_task_key(&task.id)
                            == Some(tenant.as_str()));
                owned && matches!(task.status, TaskStatus::Enqueued | TaskStatus::Processing)
            })
    }
}

struct NumberedTask {
    id: String,
    numeric: String,
    sequences: Arc<[u64]>,
    count: usize,
    explicit_deletes: usize,
    upserts: usize,
}

struct Group {
    rows: Vec<OpLogEntry>,
    tasks: Vec<NumberedTask>,
    settings: Option<crate::index::settings::IndexSettings>,
    bytes: usize,
}

enum Apply {
    Rows(Box<Group>),
    Barrier(WriteOp, tokio::sync::oneshot::Sender<Result<()>>),
}

pub(super) fn cancelled_error() -> FlapjackError {
    FlapjackError::IndexPaused(CANCELLED_REASON.into())
}

async fn tick_or_cancel(shared: &Shared) -> Result<()> {
    shared.check()?;
    tokio::select! {
        biased;
        _ = shared.cancellation.cancelled() => Err(cancelled_error()),
        _ = tokio::time::sleep(Duration::from_millis(5)) => Ok(()),
    }
}

fn panic_error(stage: &str) -> FlapjackError {
    FlapjackError::Io(format!(
        "HA {stage} panicked; retained numbered rows require recovery"
    ))
}

pub(super) async fn run(
    ctx: WriteQueueContext,
    mut rx: mpsc::Receiver<WriteOp>,
    first: WriteOp,
    cancellation: WriteQueueCancellation,
    mut cancellation_rx: watch::Receiver<bool>,
    context: HaIndexContext,
    completion: WriteQueueWorkerCompletion,
) -> Result<()> {
    let oplog = ctx
        .oplog
        .as_ref()
        .ok_or_else(|| FlapjackError::Io("HA pipeline has no oplog".into()))?;
    let applied = oplog.committed_seq()?.unwrap_or(0);
    context.publish_applied(applied);
    let shared = Arc::new(Shared {
        context,
        oplog: Arc::clone(oplog),
        admission_store: Arc::clone(&ctx.admission_store),
        tasks: Arc::clone(&ctx.tasks),
        cancellation: cancellation.clone(),
        applied: AtomicU64::new(applied),
        bytes: AtomicUsize::new(0),
        #[cfg(any(test, feature = "fault-injection"))]
        pending_tasks: AtomicUsize::new(0),
        failure: Mutex::new(None),
        writer_closed: AtomicBool::new(false),
    });
    let (tx, apply_rx) = mpsc::channel(GROUP_OPERATIONS);
    let apply_context = ctx.clone();
    let apply_shared = Arc::clone(&shared);
    let apply_cancel = cancellation.clone();
    let thread = std::thread::Builder::new()
        .name(format!("ha-apply-{}", ctx.tenant_id))
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| FlapjackError::Io(e.to_string()))?
                    .block_on(apply_loop(
                        &apply_context,
                        apply_rx,
                        &apply_shared,
                        &apply_cancel,
                    ))
            }))
            .unwrap_or_else(|_| Err(panic_error("APPLY")));
            result.map_err(|error| apply_shared.fail(error))
        })
        .map_err(|e| shared.fail(FlapjackError::Io(e.to_string())))?;
    let result = std::panic::AssertUnwindSafe(numbering_loop(
        &ctx,
        &mut rx,
        first,
        &tx,
        &shared,
        &mut cancellation_rx,
    ))
    .catch_unwind()
    .await
    .unwrap_or_else(|_| Err(panic_error("NUMBERING")))
    .map_err(|error| shared.fail(error));
    // No new append can occur after NUMBERING ends; close then drain APPLY.
    rx.close();
    drop(tx);
    let applied = thread
        .join()
        .unwrap_or_else(|_| Err(shared.fail(panic_error("APPLY join"))));
    if shared.writer_closed.load(Ordering::Acquire) {
        // This exact handle certifies that both stages ended and the native
        // writer's merge-quiescent close succeeded, even when APPLY failed.
        completion.mark_ha_pipeline_closed(shared.context.generation());
    }
    finish_result(&shared, result.and(applied))
}

fn finish_result(shared: &Shared, result: Result<()>) -> Result<()> {
    // Both receive branches may observe channel closure instead of the cancel
    // event. Inspect cancellation even when both stage results were Ok.
    let result = if shared.cancellation.is_cancelled() {
        result.and(Err(cancelled_error()))
    } else {
        result
    };
    match result {
        Err(error) => {
            // Recheck after both owners end: a concurrent admission must not
            // turn an initially idle cancel into a falsely clean completion.
            let error = shared.fail(error);
            if shared.idle_cancellation(&error) {
                Ok(())
            } else {
                shared.context.fail_pipeline(&error);
                Err(error)
            }
        }
        Ok(()) => Ok(()),
    }
}

/// An operation that APPLY runs alone once every earlier row is applied. A
/// partial update is one: its merge then reads a reader that shows every
/// earlier write, and it goes through the one-stage commit code.
fn barrier(op: &WriteOp) -> bool {
    op.actions.iter().any(|action| {
        if let WriteAction::HaMetadata(action) = action {
            return !action.replayed_task_complete();
        }
        matches!(
            action,
            WriteAction::RebuildFacets(_)
                | WriteAction::Compact
                | WriteAction::DeleteByQuery { .. }
                | WriteAction::HaSettle
                | WriteAction::PartialUpdate(_)
        )
    })
}

async fn send(tx: &mpsc::Sender<Apply>, item: Apply, shared: &Shared) -> Result<()> {
    let permit = loop {
        shared.check()?;
        tokio::select! {
            biased;
            _ = shared.cancellation.cancelled() => return Err(cancelled_error()),
            permit = tx.reserve() => break permit.map_err(|_| FlapjackError::Io("HA APPLY stopped".into()))?,
            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    };
    shared.check()?;
    permit.send(item);
    #[cfg(test)]
    writer_lifecycle::record_writer_lifecycle_publication_checkpoint(
        &shared.context.registration().tenant_id,
        "ha_apply_queued",
    );
    Ok(())
}

async fn drain(oplog: &OpLog, shared: &Shared) -> Result<()> {
    while shared.applied.load(Ordering::Acquire) != oplog.current_seq() {
        tick_or_cancel(shared).await?;
    }
    shared.check()
}

async fn barrier_reply(
    reply: tokio::sync::oneshot::Receiver<Result<()>>,
    shared: &Shared,
) -> Result<()> {
    shared.check()?;
    tokio::select! {
        biased;
        _ = shared.cancellation.cancelled() => Err(cancelled_error()),
        result = reply => result.map_err(|_| FlapjackError::Io("HA metadata owner stopped".into()))?,
    }
}

/// Test observations are tied to the actual queue's path, not a shared tenant name.
#[cfg(test)]
fn scoped_wait_observation(ctx: &WriteQueueContext, variable: &str) -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(std::env::var_os(variable)?);
    let index_path = ctx.base_path.join(&ctx.tenant_id);
    std::fs::read(path.with_extension("index-path"))
        .is_ok_and(|expected| expected == index_path.as_os_str().as_encoded_bytes())
        .then_some(path)
}

#[cfg(test)]
async fn observe_pending_metadata_reply(
    ctx: &WriteQueueContext,
    task: &str,
    wait: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let Some(path) = scoped_wait_observation(ctx, "FLAPJACK_HA_TEST_METADATA_EFFECT_GATE") else {
        return wait.await;
    };
    tokio::pin!(wait);
    loop {
        tokio::select! {
            result = wait.as_mut() => return result,
            _ = tokio::time::sleep(Duration::from_millis(5)) => {
                // The test writes this only after enqueueing its later work.
                // Observe Pending on this exact reply after that positive gate;
                // an earlier poll cannot certify that NUMBERING is still parked.
                if std::fs::read(path.with_extension("expected-task"))
                    .is_ok_and(|expected| expected == task.as_bytes())
                {
                    if let std::task::Poll::Ready(result) = futures::poll!(wait.as_mut()) {
                        return result;
                    }
                    crate::index::utils::atomic_write(
                        &path.with_extension("numbering-waiting"),
                        task.as_bytes(),
                    )?;
                    return wait.await;
                }
            }
        }
    }
}

#[cfg(test)]
fn observe_global_capacity_retry(ctx: &WriteQueueContext, elapsed: Duration) -> Result<()> {
    if elapsed >= writer_acquire_timeout().saturating_mul(4) {
        if let Some(path) = scoped_wait_observation(ctx, "FLAPJACK_HA_TEST_GLOBAL_WRITER_WAIT_GATE")
        {
            std::fs::write(path.with_extension("reached"), b"retried")?;
        }
    }
    Ok(())
}

async fn wait_for_space(bytes: usize, shared: &Shared) -> Result<()> {
    while shared.bytes.load(Ordering::Acquire) != 0
        && shared.bytes.load(Ordering::Acquire).saturating_add(bytes) > UNAPPLIED_BYTES
    {
        tick_or_cancel(shared).await?;
    }
    Ok(())
}

#[cfg(any(test, feature = "fault-injection"))]
async fn metadata_checkpoint(ctx: &WriteQueueContext, op: &WriteOp, shared: &Shared) -> Result<()> {
    if matches!(op.actions.first(), Some(WriteAction::HaMetadata(_))) {
        ha_metadata::metadata_flush_checkpoint(ctx, shared.pending_tasks.load(Ordering::Acquire))
            .await?;
    }
    Ok(())
}

async fn numbering_loop(
    ctx: &WriteQueueContext,
    rx: &mut mpsc::Receiver<WriteOp>,
    first: WriteOp,
    tx: &mpsc::Sender<Apply>,
    shared: &Shared,
    cancellation_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let oplog = ctx.oplog.as_ref().unwrap();
    let mut next = Some(first);
    loop {
        shared.check()?;
        let mut op = match next.take() {
            Some(op) => op,
            None => {
                let receive = async {
                    tokio::select! {
                        op = rx.recv() => Ok(op),
                        _ = cancellation_rx.changed() => Ok(None),
                        _ = shared.context.pipeline_held() => shared.check().map(|_| None),
                    }
                };
                #[cfg(test)]
                let receive = shared.context.observe_idle_receive(0, receive);
                match receive.await? {
                    Some(op) => op,
                    None => return Ok(()),
                }
            }
        };
        let query = match op.actions.as_slice() {
            [WriteAction::DeleteByQuery {
                filter,
                max_matches,
            }] => Some((filter.clone(), *max_matches)),
            _ => None,
        };
        if let Some((filter, max_matches)) = query.as_ref() {
            drain(oplog, shared).await?;
            #[cfg(any(test, feature = "fault-injection"))]
            ha_metadata::document_checkpoint(ctx).await?;
            match ha_actions::delete_query_actions(ctx, filter, *max_matches) {
                Ok(actions) => op.actions = actions,
                Err(error) => {
                    finalization::mark_tasks_failed(
                        &ctx.tasks,
                        std::slice::from_ref(&op.task_id),
                        &error,
                    );
                    ctx.admission_store.remove_task(&op.task_id)?;
                    continue;
                }
            }
        }
        if barrier(&op) {
            #[cfg(any(test, feature = "fault-injection"))]
            metadata_checkpoint(ctx, &op, shared).await?;
            drain(oplog, shared).await?;
            let (done, settled) = tokio::sync::oneshot::channel();
            #[cfg(test)]
            let task_id = op.task_id.clone();
            send(tx, Apply::Barrier(op, done), shared).await?;
            let wait = barrier_reply(settled, shared);
            #[cfg(test)]
            let wait = observe_pending_metadata_reply(ctx, &task_id, wait);
            wait.await?;
            continue;
        }
        let preparation_started = Instant::now();
        let settings = load_write_settings(&ctx.base_path, &ctx.tenant_id)?;
        let mut tasks = Vec::new();
        let mut operations = Vec::new();
        let mut bytes = 0;
        let mut current = Some(op);
        while let Some(op) = current.take() {
            shared.check()?;
            #[cfg(any(test, feature = "fault-injection"))]
            if std::env::var("FLAPJACK_HA_TEST_PANIC_NUMBERING").as_deref() == Ok("1") {
                panic!("injected HA NUMBERING panic");
            }
            #[cfg(any(test, feature = "fault-injection"))]
            ha_metadata::document_checkpoint(ctx).await?;
            let numeric = mark_task_processing(&ctx.tasks, &op.task_id);
            let prepared = prepare(ctx, &op, settings.as_ref(), &numeric);
            match prepared {
                Ok(rows) => {
                    bytes += rows
                        .iter()
                        .map(|row| row.op_type.len() + row.payload.to_string().len() + 256)
                        .sum::<usize>();
                    let explicit_deletes = rows.iter().filter(|r| r.op_type == "delete").count();
                    let upserts = rows.iter().filter(|r| r.op_type == "upsert").count();
                    let count = upserts + explicit_deletes;
                    tasks.push(NumberedTask {
                        id: op.task_id.clone(),
                        numeric,
                        sequences: Arc::from([]),
                        count,
                        explicit_deletes,
                        upserts,
                    });
                    operations.push((op.task_id, rows));
                }
                Err(error) => {
                    if op.actions.iter().any(|action| {
                        matches!(
                            action,
                            WriteAction::UpsertWithOrigin { .. }
                                | WriteAction::DeleteWithOrigin { .. }
                        )
                    }) {
                        // A source-numbered replay is not a fresh client
                        // validation refusal. Hold instead of retracting it.
                        return Err(error);
                    }
                    // This entire operation was rejected before any allocation.
                    finalization::mark_tasks_failed(
                        &ctx.tasks,
                        std::slice::from_ref(&op.task_id),
                        &error,
                    );
                    ctx.admission_store.remove_task(&op.task_id)?;
                }
            }
            if query.is_some() || operations.len() >= GROUP_OPERATIONS || bytes >= GROUP_BYTES {
                break;
            }
            match rx.try_recv() {
                Ok(op) if barrier(&op) => {
                    next = Some(op);
                    break;
                }
                Ok(op) => current = Some(op),
                Err(_) => break,
            }
        }
        let preparation_elapsed = preparation_started.elapsed();
        let task_ids = numbered_task_ids(&tasks);
        observe_task_phase(&task_ids, "prepare_batch", preparation_started);
        if tasks.is_empty() {
            continue;
        }
        wait_for_space(bytes, shared).await?;
        shared.check()?;
        let (appended, append_elapsed) = append_numbered_tasks(oplog, operations, &task_ids)?;
        for (task, receipts) in tasks.iter_mut().zip(appended.receipts) {
            task.sequences = receipts.iter().map(|r| r.seq).collect();
            for id in [&task.id, &task.numeric] {
                ctx.tasks.alter(id, |_, mut info| {
                    info.committed_oplog_seqs = Some(Arc::clone(&task.sequences));
                    info.received_documents = task.count;
                    if task.count == 0 {
                        // Public no-effect work carries one replayable marker.
                        // Its exact certificate is available before APPLY too.
                        info.ha_noop_source_seq = task.sequences.last().copied();
                    }
                    if let Some(timing) = &info.write_timing {
                        timing.numbered(preparation_started, preparation_elapsed, append_elapsed);
                    }
                    info
                });
            }
        }
        oplog.raise_ha_upload_ceiling(oplog.current_seq())?;
        shared.context.notify_numbered();
        let rows = appended.rows;
        observe_numbered_mapping(ctx, &task_ids);
        shared.bytes.fetch_add(bytes, Ordering::AcqRel);
        #[cfg(any(test, feature = "fault-injection"))]
        shared
            .pending_tasks
            .fetch_add(tasks.len(), Ordering::AcqRel);
        send(
            tx,
            Apply::Rows(Box::new(Group {
                rows,
                tasks,
                settings,
                bytes,
            })),
            shared,
        )
        .await?;
    }
}

fn numbered_task_ids(tasks: &[NumberedTask]) -> Vec<String> {
    let mut ids: Vec<_> = tasks.iter().map(|task| task.id.clone()).collect();
    ids.sort();
    ids.dedup();
    ids
}

fn observe_task_phase(tasks: &[String], phase: &str, started: Instant) {
    WRITE_TIMING_TASKS.sync_scope(tasks.to_vec(), || observe_write_queue_phase(phase, started));
}

fn append_numbered_tasks(
    oplog: &OpLog,
    operations: Vec<(String, Vec<OpLogOperation>)>,
    tasks: &[String],
) -> Result<(crate::index::oplog::AppendedTaskGroup, Duration)> {
    let started = Instant::now();
    let receipts = oplog.append_task_group_with_rows(operations);
    let elapsed = started.elapsed();
    observe_task_phase(tasks, PHASE_OPLOG_APPEND, started);
    receipts.map(|receipts| (receipts, elapsed))
}

fn observe_numbered_mapping(ctx: &WriteQueueContext, task_ids: &[String]) {
    if tracing::enabled!(target: "flapjack_write_timing", tracing::Level::DEBUG) {
        // NUMBERING hands its own rows directly to APPLY. Measured reads
        // belong to the committed-only uploader, before remote confirmation.
        let numbers: Vec<_> = task_ids
            .iter()
            .filter_map(|id| ctx.tasks.get(id).map(|task| task.numeric_id))
            .collect();
        tracing::debug!(target: "flapjack_write_timing", phase="batch_map",
            task_ids=?task_ids, task_numbers=?numbers);
    }
}

fn prepare(
    ctx: &WriteQueueContext,
    op: &WriteOp,
    settings: Option<&crate::index::settings::IndexSettings>,
    numeric: &str,
) -> Result<Vec<OpLogOperation>> {
    let framed = ctx
        .tasks
        .get(&op.task_id)
        .is_some_and(|task| task.ha_registration_generation.is_some() || task.ha_retry.is_some());
    let mut rows = Vec::with_capacity(op.actions.len());
    for action in &op.actions {
        let (kind, body, origin) = match action {
            WriteAction::Add(doc) | WriteAction::Upsert(doc) => (
                "upsert",
                serde_json::json!({"objectID":doc.id,"body":doc.to_json()}),
                None,
            ),
            WriteAction::Delete(id) => ("delete", serde_json::json!({"objectID":id}), None),
            WriteAction::UpsertWithOrigin { doc, origin } => (
                "upsert",
                serde_json::json!({"objectID":doc.id,"body":doc.to_json()}),
                Some(origin.clone()),
            ),
            WriteAction::DeleteWithOrigin { object_id, origin } => (
                "delete",
                serde_json::json!({"objectID":object_id}),
                Some(origin.clone()),
            ),
            WriteAction::HaMetadata(action) if action.replayed_task_complete() => {
                let row = action.replay.as_ref().unwrap();
                (
                    "task_complete",
                    action.payload.clone(),
                    Some(
                        ReplicatedWriteOrigin::new(row.timestamp_ms, row.node_id.clone())
                            .with_origin_seq(row.seq),
                    ),
                )
            }
            _ => {
                return Err(FlapjackError::InvalidDocument(
                    "unsupported HA pipeline record action".into(),
                ))
            }
        };
        let mut payload = if kind == "task_complete" {
            crate::index::ha_log::metadata::Plan::prepare(
                &ctx.base_path.join(&ctx.tenant_id),
                kind,
                &body,
            )?;
            body
        } else {
            ha_rows::prepare_row(&ctx.index, settings, kind, &body)?.payload
        };
        if let Some(frame) = origin.as_ref().and_then(|origin| origin.ha_task.as_ref()) {
            frame.insert(&mut payload)?;
        }
        if let Some(mark) = origin.as_ref().and_then(|o| o.ha_retry_row.as_ref()) {
            mark.insert(&mut payload)?;
        }
        if let Some(record) = origin.as_ref().and_then(|o| o.ha_retry.as_ref()) {
            record.insert(&mut payload)?;
        }
        rows.push(match origin {
            Some(origin) => OpLogOperation::replicated(kind, payload, origin.into_oplog_origin()),
            None => OpLogOperation::local(kind, payload),
        });
    }
    if framed {
        let number = numeric
            .parse()
            .map_err(|_| FlapjackError::WriteAckTimeout)?;
        frame_client_operations(&mut rows, number, true)?;
        if let Some(record) = ctx.tasks.get(&op.task_id).and_then(|t| t.ha_retry.clone()) {
            crate::index::ha_log::task_numbers::retry_results::attach(&mut rows, &record)?;
        }
    }
    Ok(rows)
}

enum ApplyReceive {
    Item(Option<Apply>),
    WriterWaiter,
}

async fn apply_loop(
    ctx: &WriteQueueContext,
    mut rx: mpsc::Receiver<Apply>,
    shared: &Shared,
    cancellation: &WriteQueueCancellation,
) -> Result<()> {
    let mut writer = None;
    let mut pending = None;
    let budget = ctx.index.memory_budget();
    let mut waiters = budget.writer_waiter_events();
    let result = std::panic::AssertUnwindSafe(async {
        loop {
            shared.check()?;
            let item = if let Some(item) = pending.take() {
                item
            } else {
                let receive = async {
                    tokio::select! {
                        item = rx.recv() => Ok(ApplyReceive::Item(item)),
                        _ = cancellation.cancelled() => Err(cancelled_error()),
                        _ = shared.context.pipeline_held() => shared.check().map(|_| ApplyReceive::Item(None)),
                        changed = waiters.changed(), if writer.is_some() => {
                            // Only reset_for_test drops the sender while this budget lives.
                            if changed.is_err() { waiters = budget.writer_waiter_events(); }
                            Ok(ApplyReceive::WriterWaiter)
                        }
                    }
                };
                #[cfg(test)]
                let receive = shared.context.observe_idle_receive(1, receive);
                match receive.await? {
                    ApplyReceive::Item(Some(item)) => item,
                    ApplyReceive::Item(None) => break,
                    ApplyReceive::WriterWaiter => {
                        writer_lifecycle::yield_writer_to_waiter_after_merge_quiescence(ctx, &mut writer, cancellation)?;
                        continue;
                    }
                }
            };
            match item {
                Apply::Rows(mut group) => {
                    while group.bytes < GROUP_BYTES {
                        match rx.try_recv() {
                            Ok(Apply::Rows(mut more))
                                if group.bytes + more.bytes <= GROUP_BYTES =>
                            {
                                group.bytes += more.bytes;
                                group.rows.append(&mut more.rows);
                                group.tasks.append(&mut more.tasks);
                            }
                            Ok(item) => {
                                pending = Some(item);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    apply_group(ctx, &mut writer, &group, shared, cancellation).await?;
                }
                Apply::Barrier(op, done) => {
                    let result = if let Some(WriteAction::HaMetadata(action)) = op.actions.first() {
                        ha_metadata::apply(
                            ctx,
                            &mut writer,
                            &mut Vec::new(),
                            &op,
                            action,
                            cancellation,
                        )
                        .await
                    } else {
                        handle_received_write_op(
                            ctx,
                            &mut writer,
                            &mut Vec::new(),
                            op,
                            1,
                            cancellation,
                        )
                        .await
                        .map(|_| ())
                    };
                    if result.is_ok() {
                        publish_applied(ctx, shared)?;
                    }
                    let _ = done.send(result.clone());
                    result?;
                }
            }
            if writer.is_some() {
                // Completed native effects have released finalization. Offer
                // the slot now even while the next APPLY item is already ready.
                writer_lifecycle::yield_writer_to_waiter_after_merge_quiescence(
                    ctx,
                    &mut writer,
                    cancellation,
                )?;
            }
        }
        Ok(())
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|_| Err(panic_error("APPLY")));
    // Release uncertain replay/metadata waiters before a possibly long native
    // merge-quiescent close. Known no-row refusals have settled at this point.
    // The run owner repeats this decision after both stages have ended.
    let result = finish_result(shared, result);
    // Publication failures already hold and evict under the record write guard.
    // Earlier failures have changed no shared cache. This still runs inside the
    // captured worker before completion, even when its native writer slot is empty.
    let close = writer_lifecycle::close_writer_after_cancellation(ctx, &mut writer);
    if close.is_ok() {
        shared.writer_closed.store(true, Ordering::Release);
    }
    result.and(close)
}

fn publish_applied(ctx: &WriteQueueContext, shared: &Shared) -> Result<()> {
    let applied = ctx.oplog.as_ref().unwrap().committed_seq()?.unwrap_or(0);
    shared.context.publish_applied(applied);
    shared.applied.store(applied, Ordering::Release);
    Ok(())
}

async fn apply_group(
    ctx: &WriteQueueContext,
    writer: &mut Option<crate::index::ManagedIndexWriter>,
    group: &Group,
    shared: &Shared,
    cancellation: &WriteQueueCancellation,
) -> Result<()> {
    timing::BATCH_TIMING
        .scope(
            std::cell::Cell::new(timing::WriteTiming {
                batch_started_at: Some(Instant::now()),
                ..Default::default()
            }),
            apply_group_timed(ctx, writer, group, shared, cancellation),
        )
        .await
}

async fn apply_group_timed(
    ctx: &WriteQueueContext,
    writer: &mut Option<crate::index::ManagedIndexWriter>,
    group: &Group,
    shared: &Shared,
    cancellation: &WriteQueueCancellation,
) -> Result<()> {
    if tracing::enabled!(target: "flapjack_write_timing", tracing::Level::DEBUG) {
        let mut tasks: Vec<_> = group.tasks.iter().map(|task| task.id.clone()).collect();
        tasks.sort();
        tasks.dedup();
        WRITE_TIMING_TASKS
            .scope(
                tasks,
                apply_group_inner(ctx, writer, group, shared, cancellation),
            )
            .await
    } else {
        apply_group_inner(ctx, writer, group, shared, cancellation).await
    }
}

fn check_before_apply(
    shared: &Shared,
    permit: &mut crate::index::oplog::OpLogFinalizationPermit,
) -> Result<()> {
    if let Err(error) = shared.check() {
        // Acquiring the permit opened no native or durable effect.
        permit.mark_safe();
        return Err(error);
    }
    Ok(())
}

async fn apply_group_inner(
    ctx: &WriteQueueContext,
    writer: &mut Option<crate::index::ManagedIndexWriter>,
    group: &Group,
    shared: &Shared,
    cancellation: &WriteQueueCancellation,
) -> Result<()> {
    let oplog = ctx.oplog.as_ref().unwrap();
    let started = Instant::now();
    if !group.rows.is_empty() {
        #[cfg(any(test, feature = "fault-injection"))]
        ha_metadata::metadata_named_checkpoint(
            ctx,
            "FLAPJACK_HA_TEST_APPLY_GATE",
            group.rows.last().unwrap().seq,
        )?;
        #[cfg(any(test, feature = "fault-injection"))]
        finalization::inject_finalization_fault(
            &ctx.tenant_id,
            FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit,
        )?;
        let active = writer_lifecycle::writer_for_queue(ctx, writer, cancellation).await?;
        let acquire = oplog.acquire_finalization();
        #[cfg(test)]
        let acquire =
            writer_lifecycle::pending_checkpoint(&ctx.tenant_id, "ha_finalization_wait", acquire);
        let mut permit = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(cancelled_error()),
            permit = acquire => permit?,
        };
        check_before_apply(shared, &mut permit)?;
        #[cfg(feature = "fault-injection")]
        if std::env::var("FLAPJACK_HA_TEST_PANIC_APPLY")
            .is_ok_and(|value| value == "1" || value == ctx.tenant_id.as_str())
        {
            panic!("injected HA APPLY panic");
        }
        #[cfg(any(debug_assertions, test, feature = "test-support"))]
        if let Some(delay) = write_queue_test_commit_delay(ctx.tenant_id.as_str()) {
            // Match the existing native-commit stall fixture on this dedicated
            // APPLY thread; keep promotion's deadline and replay ownership real.
            std::thread::sleep(delay);
        }
        let manager = ctx
            .manager
            .upgrade()
            .ok_or_else(|| FlapjackError::Io("index manager dropped".into()))?;
        // Task evidence may precede APPLY: publication still requires applied
        // and confirmed coverage. Its sync and trim never hold search readers.
        crate::index::ha_log::task_numbers::record_applied_tasks(
            Some(oplog),
            &ctx.base_path.join(&ctx.tenant_id),
            &group.rows,
        )?;
        ha_rows::apply_rows(
            ha_rows::ApplyRowsContext {
                manager: &manager,
                index: &ctx.index,
                writer: active,
                tenant: &ctx.tenant_id,
                path: &ctx.base_path.join(&ctx.tenant_id),
                settings: group.settings.as_ref(),
                ha_context: Some(&shared.context),
            },
            &group.rows,
            || {
                if group.rows.iter().any(|row| row.op_type != "task_complete") {
                    finalization::persist_index_metadata(
                        &ctx.base_path,
                        &ctx.tenant_id,
                        started.elapsed().as_secs(),
                    );
                }
                permit.advance_committed_seq(
                    group.rows.last().unwrap().seq,
                    group.rows.iter().map(|r| r.seq),
                )?;
                Ok(())
            },
        )?;
        permit.mark_safe();
    }
    // NUMBERING already attached these exact sequences. No version receipt and
    // no overwrite of sequence evidence during publication.
    let mut logs = Vec::new();
    for task in &group.tasks {
        ctx.admission_store.remove_task(&task.id)?;
        let mut timing = None;
        for id in [&task.id, &task.numeric] {
            ctx.tasks.alter(id, |_, mut info| {
                let current = info.write_timing.take();
                if timing.is_none() {
                    timing = current;
                }
                info.status = TaskStatus::Succeeded;
                info.ha_retry = None;
                info.indexed_documents = task.count;
                if task.count == 0 {
                    info.ha_noop_source_seq =
                        task.sequences.last().copied().or(Some(oplog.current_seq()));
                }
                info.explicit_delete_term_count = task.explicit_deletes;
                info.document_write_delete_term_count = task.upserts;
                info
            });
        }
        logs.extend(timing::finish(timing, "succeeded"));
    }
    publish_applied(ctx, shared)?;
    shared.bytes.fetch_sub(group.bytes, Ordering::AcqRel);
    #[cfg(any(test, feature = "fault-injection"))]
    shared
        .pending_tasks
        .fetch_sub(group.tasks.len(), Ordering::AcqRel);
    drop(logs);
    Ok(())
}

pub(super) async fn acquire_writer(
    ctx: &WriteQueueContext,
    context: &HaIndexContext,
    cancellation: &WriteQueueCancellation,
) -> Result<crate::index::ManagedIndexWriter> {
    let mut waiter = None;
    let mut busy_since = None;
    #[cfg(test)]
    let mut capacity_since = None;
    let mut backoff = Duration::from_millis(5);
    loop {
        context.pipeline_check()?;
        if cancellation.is_cancelled() {
            return Err(FlapjackError::IndexPaused(
                "HA native writer acquisition cancelled; numbered rows retained".into(),
            ));
        }
        match ctx.index.writer_with_size(ctx.writer_buffer_size) {
            Ok(writer) => {
                observe_write_queue_writer_opened(&ctx.tenant_id);
                return Ok(writer);
            }
            Err(FlapjackError::TooManyConcurrentWrites { .. }) => {
                // Global capacity contention alone must never hold an index.
                // Its wait consumes none of the per-index native-lock budget.
                busy_since = None;
                backoff = Duration::from_millis(5);
                waiter.get_or_insert_with(|| ctx.index.memory_budget().register_writer_waiter());
                #[cfg(test)]
                observe_global_capacity_retry(
                    ctx,
                    capacity_since.get_or_insert_with(Instant::now).elapsed(),
                )?;
                tokio::time::sleep(backoff).await;
            }
            Err(FlapjackError::Tantivy(message))
                if message.contains("Failed to acquire Lockfile: LockBusy") =>
            {
                waiter = None;
                let elapsed = busy_since.get_or_insert_with(Instant::now).elapsed();
                let budget = writer_acquire_timeout();
                if elapsed >= budget {
                    return Err(FlapjackError::IndexPaused(format!("HA native writer lock remained busy for {budget:?}; numbered rows retained")));
                }
                tokio::time::sleep(backoff.min(budget - elapsed)).await;
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
#[path = "ha_pipeline_wait_tests.rs"]
mod wait_tests;

#[cfg(test)]
#[path = "ha_pipeline_idle_tests.rs"]
mod idle_tests;
