//! Stock ID plus exact operations identifies a save, including disconnected callers.
use super::*;
#[path = "retry_load.rs"]
mod load;
#[path = "retry_memory.rs"]
mod memory;
use axum::http::StatusCode;
use flapjack::index::ha_log::task_numbers::retry_results::{
    now_ms, published, wait_published, Capture, Ledger, Record, MAX_BYTES, MAX_ENTRIES,
    RETENTION_MS,
};

#[derive(Default)]
pub(super) struct Durable {
    state: Mutex<Runtime>,
    loading: Mutex<load::Gates>,
    pruning: std::sync::atomic::AtomicBool,
    gates: Mutex<load::Gates>,
}
#[derive(Default)]
struct Runtime {
    ledger: Ledger,
    epochs: HashMap<String, Epoch>,
    pending: HashMap<String, Arc<Capture>>,
    pending_bytes: usize,
    epoch_bytes: usize,
    epoch_deadlines: HashMap<String, u64>,
    prune_after: u64,
}
impl Durable {
    #[cfg(test)]
    fn gate(&self, key: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        load::gate(&mut self.gates.lock().unwrap(), key)
    }
    pub(super) fn invalidate(&self, index: &str) {
        for capture in self.state.lock().unwrap().pending.values() {
            if capture.record.index == index {
                capture.invalidate();
            }
        }
    }
}
#[derive(Clone, Copy)]
pub(super) struct RequestDeadline(pub tokio::time::Instant);
pub(super) fn deadline_expired() -> Response {
    let mut response = error(
        StatusCode::SERVICE_UNAVAILABLE,
        "HA write confirmation deadline expired",
    );
    response.headers_mut().insert(
        "x-flapjack-write-ambiguous",
        axum::http::HeaderValue::from_static("true"),
    );
    response
}
pub(super) async fn read_body(
    body: Body,
    deadline: Option<tokio::time::Instant>,
) -> Option<Result<axum::body::Bytes, axum::Error>> {
    match deadline {
        Some(deadline) => {
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::timeout_at(deadline, to_bytes(body, usize::MAX))
                .await
                .ok()
        }
        None => Some(to_bytes(body, usize::MAX).await),
    }
}
fn error(status: StatusCode, message: &str) -> Response {
    crate::error_response::json_error(status, message)
}
fn unavailable() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Retry history unavailable; retry later",
    )
}
fn reply(mut plan: Plan, record: Record) -> Response {
    if let Some(positions) = record.generated {
        for (position, id) in positions.into_iter().zip(record.ids) {
            let Some(slot) = plan.ids.get_mut(position) else {
                return unavailable();
            };
            *slot = id;
        }
    } else {
        plan.ids = record.ids;
    }
    if matches!(plan.kind, Kind::DeleteQuery) {
        return Json(serde_json::json!({"taskID":record.number,"updatedAt":record.at}))
            .into_response();
    }
    plan.response_at(record.number, record.at)
}
pub(super) fn identity(request: &Request) -> Result<Option<(String, String)>, &'static str> {
    let invalid = || "Invalid request-id";
    let mut ids = request
        .headers()
        .get_all("request-id")
        .iter()
        .map(|h| h.to_str().map(str::to_owned))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
    {
        if key.eq_ignore_ascii_case("x-algolia-request-id") {
            ids.push(value.into_owned());
        } else {
            query.append_pair(&key, &value);
        }
    }
    let Some(id) = ids.first() else {
        return Ok(None);
    };
    if id.is_empty() || id.len() > 128 || !id.is_ascii() || ids.iter().any(|other| other != id) {
        return Err(invalid());
    }
    Ok(Some((
        id.clone(),
        format!("{}?{}", request.uri().path(), query.finish()),
    )))
}
pub(super) async fn run(
    state: Arc<AppState>,
    index: String,
    key: String,
    fingerprint: String,
    plan: Plan,
    mut request: Request,
    next: Next,
) -> Response {
    let deadline = request.extensions().get::<RequestDeadline>().map_or_else(
        || state.manager.ha_log().unwrap().write_deadline(),
        |value| value.0,
    );
    request.extensions_mut().insert(RequestDeadline(deadline));
    if tokio::time::Instant::now() >= deadline {
        return deadline_expired();
    }
    tokio::time::timeout_at(
        deadline,
        run_inner(state, index, key, fingerprint, plan, request, next),
    )
    .await
    .unwrap_or_else(|_| deadline_expired())
}
async fn run_inner(
    state: Arc<AppState>,
    index: String,
    key: String,
    fingerprint: String,
    plan: Plan,
    mut request: Request,
    next: Next,
) -> Response {
    let deadline = request.extensions().get::<RequestDeadline>().unwrap().0;
    let cache = &state.idempotency_cache.retry_adoption.1;
    let Some(gate) = load::gate_until(&cache.gates, &key, deadline).await else {
        return unavailable();
    };
    let guard = gate.lock_owned().await;
    let log = state.manager.ha_log().unwrap();
    let Some(context) = log.index_context(&index) else {
        return unavailable();
    };
    // Canonical catch-up must finish before an absent key can authorize a save.
    if log.admit(&index).is_err() {
        return FlapjackError::WriteNotApplied.into_response();
    }
    let epoch = (
        context.generation(),
        state.idempotency_cache.retry_adoption.era(&index),
    );
    if epoch.1 == NO_ERA {
        return unavailable();
    }
    let (epoch_changed, evicted, recovered) = {
        let Some(runtime) = load::lock_until(&cache.state, deadline).await else {
            return deadline_expired();
        };
        let changed = runtime.epochs.get(&index) != Some(&epoch);
        let evicted = runtime.pending.get(&key).cloned().filter(|c| {
            c.task()
                .is_some_and(|t| state.manager.get_task(&t.id).is_err())
        });
        let recovered = matches!(runtime.ledger.entries.get(&key), Some((1.., _)));
        (changed, evicted, recovered)
    };
    let reload = epoch_changed || (evicted.is_some() && !recovered);
    let loading = if reload {
        let Some(loading) =
            ensure_loaded(&state, &index, &key, epoch, evicted.is_some(), deadline).await
        else {
            return unavailable();
        };
        Some(loading)
    } else {
        None
    };
    let existing = {
        let Some(mut runtime) = load::lock_until(&cache.state, deadline).await else {
            return deadline_expired();
        };
        runtime.expire_if_due();
        if runtime
            .ledger
            .entries
            .get(&key)
            .is_some_and(|(_, r)| r.expires <= now_ms())
        {
            runtime.prune_pending();
        }
        runtime
            .ledger
            .entries
            .get(&key)
            .cloned()
            .map(|(seq, record)| (seq, record, runtime.pending.get(&key).cloned()))
    };
    drop(loading);
    Durable::maintain(&state.idempotency_cache.retry_adoption);
    let mut owned_plan = Some(plan); // A no-reply path retains the original IDs.
    if let Some(response) = replay_existing(
        &state,
        &mut owned_plan,
        existing,
        evicted,
        &fingerprint,
        &context,
        deadline,
    )
    .await
    {
        return response;
    }
    let plan = owned_plan.expect("continuing admission retains its plan");
    let mut record = Record {
        index: index.clone(),
        key: key.clone(),
        fingerprint,
        expires: now_ms() + RETENTION_MS,
        number: 0,
        ids: plan
            .generated
            .iter()
            .map(|&position| plan.ids[position].clone())
            .collect(),
        generated: Some(plan.generated.clone()),
        at: chrono::Utc::now().to_rfc3339(),
        ..Record::default()
    };
    let progress = {
        let Some(runtime) = load::lock_until(&cache.state, deadline).await else {
            return deadline_expired();
        };
        runtime.ledger.progress.get(&record.short_key()).cloned()
    };
    let mut seen = std::collections::BTreeMap::new();
    if let Some((expiry, rows)) = progress.filter(|(expiry, _)| *expiry > now_ms()) {
        if rows.values().any(|&seq| !published(log, &context, seq)) {
            return unavailable();
        }
        if matches!(plan.kind, Kind::DeleteQuery) {
            // No original selection survived this cut: give main's answer,
            // without promising that newly matching records are excluded.
            return next.run(request).await;
        }
        if !matches!(plan.kind, Kind::Batch) {
            return unavailable();
        }
        record.expires = expiry;
        request = match resume(request, &plan.ids, &rows).await {
            Some(r) => r,
            None => return unavailable(),
        };
        seen = rows;
    }
    record.set_operations(&plan.ids, &seen);
    let capture = match Capture::new(record, Some(context.generation())) {
        Ok(c) => c,
        Err(_) => return unavailable(),
    };
    {
        let Some(mut runtime) = load::lock_until(&cache.state, deadline).await else {
            return deadline_expired();
        };
        if tokio::time::Instant::now() >= deadline {
            return deadline_expired();
        }
        if state.idempotency_cache.retry_adoption.era(&index) != epoch.1 {
            return unavailable();
        }
        if !runtime.retain_capture(capture.clone()) {
            return unavailable();
        }
    }
    Durable::maintain(&state.idempotency_cache.retry_adoption);
    execute(state, key, plan, capture, request, next, guard).await
}
async fn replay_existing(
    state: &AppState,
    plan: &mut Option<Plan>,
    existing: Option<(u64, Record, Option<Arc<Capture>>)>,
    evicted: Option<Arc<Capture>>,
    fingerprint: &str,
    context: &flapjack::index::ha_log::HaIndexContext,
    deadline: tokio::time::Instant,
) -> Option<Response> {
    if let Some((seq, record, pending)) = existing {
        if record.fingerprint != fingerprint {
            return Some(unavailable());
        }
        if seq > 0 && evicted.is_some() {
            let plan = plan.take().unwrap();
            let answer =
                recovered_reply(state, plan, record, evicted, seq, context, deadline).await;
            return Some(answer);
        }
        if let Some(capture) = pending {
            if let Some(task) = capture.task() {
                let plan = plan.take().unwrap();
                let response = match if state.manager.get_task(&task.id).is_err() {
                    Err(FlapjackError::WriteAckTimeout)
                } else {
                    state.manager.wait_for_write_durable(&task.id).await
                } {
                    Ok(()) => match complete(state, &plan, &capture) {
                        Some(record) => reply(plan, record),
                        None => unavailable(),
                    },
                    Err(error) => plan.error_response(task.numeric_id, error),
                };
                return Some(response);
            }
            // The disconnected request never admitted a task: there is no effect.
        } else {
            let plan = plan.take().unwrap();
            let answer =
                recovered_reply(state, plan, record, evicted, seq, context, deadline).await;
            return Some(answer);
        }
    }
    None
}
async fn ensure_loaded(
    state: &AppState,
    index: &str,
    key: &str,
    epoch: Epoch,
    evicted: bool,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let cache = &state.idempotency_cache.retry_adoption.1;
    let gate = load::gate_until(&cache.loading, index, deadline).await?;
    let loading = gate.lock_owned().await;
    let current = {
        let runtime = load::lock_until(&cache.state, deadline).await?;
        runtime.epochs.get(index) == Some(&epoch)
    };
    if !evicted && current {
        return Some(loading);
    }
    let manager = state.manager.clone();
    let owner = state.idempotency_cache.retry_adoption.clone();
    let index = index.to_owned();
    let key = key.to_owned();
    match load::read(loading, move || {
        bootstrap(manager, owner, index, key, epoch, evicted)
    })
    .await
    {
        Ok((Ok(()), loading)) => Some(loading),
        _ => None,
    }
}
// Completion warms the same epoch even if its HTTP waiter has already left.
fn bootstrap(
    manager: Arc<IndexManager>,
    owner: Arc<Cache>,
    index: String,
    key: String,
    epoch: Epoch,
    evicted: bool,
) -> Result<(), FlapjackError> {
    let log = manager.ha_log().ok_or(FlapjackError::WriteAckTimeout)?;
    let context = log
        .index_context(&index)
        .filter(|context| context.generation() == epoch.0)
        .ok_or(FlapjackError::WriteAckTimeout)?;
    // Pin this generation before opening its files, and keep it past the last
    // write: deletion waits for this blocking work, not for its HTTP caller.
    // Order: publication pin, ProjectionOwner, native guards. The pin never
    // waits; a pending deletion refuses it.
    let _pin = context.pin(&manager, log)?;
    let oplog = manager
        .get_existing_oplog(&index)?
        .ok_or(FlapjackError::WriteAckTimeout)?;
    let ledger = Ledger::load_owned(
        &oplog,
        &manager.base_path.join(&index),
        oplog.committed_seq()?.unwrap_or(0),
    )?;
    let mut runtime = owner
        .1
        .state
        .lock()
        .map_err(|_| FlapjackError::WriteAckTimeout)?;
    runtime.expire_if_due();
    if context.check_current(log).is_err()
        || owner.era(&index) != epoch.1
        || !runtime.merge_loaded(&index, &key, epoch, evicted, ledger)
    {
        return Err(FlapjackError::WriteAckTimeout);
    }
    drop(runtime);
    Durable::maintain(&owner);
    Ok(())
}
async fn execute(
    state: Arc<AppState>,
    key: String,
    plan: Plan,
    capture: Arc<Capture>,
    request: Request,
    next: Next,
    guard: tokio::sync::OwnedMutexGuard<()>,
) -> Response {
    // The admitted handler and its completion outlive a disconnected HTTP waiter.
    tokio::spawn(async move {
        let _guard = guard;
        let cache = &state.idempotency_cache.retry_adoption.1;
        let deadline = request.extensions().get::<RequestDeadline>().unwrap().0;
        let response = if tokio::time::Instant::now() >= deadline {
            deadline_expired()
        } else {
            tokio::time::timeout_at(deadline, capture.run(next.run(request)))
                .await
                .unwrap_or_else(|_| deadline_expired())
        };
        if capture.task().is_none() {
            let mut runtime = cache.state.lock().unwrap();
            if runtime
                .pending
                .get(&key)
                .is_some_and(|c| Arc::ptr_eq(c, &capture))
            {
                runtime.remove_pending(&key);
                if let Some((_, record)) = runtime.ledger.entries.remove(&key) {
                    runtime.ledger.bytes -= record.cost();
                }
            }
        }
        if complete(&state, &plan, &capture).is_none() && capture.task().is_some() {
            let (state, plan, capture) = (state.clone(), plan.clone(), capture.clone());
            tokio::spawn(async move {
                while capture.record.expires > now_ms() {
                    if complete(&state, &plan, &capture).is_some() {
                        break;
                    }
                    if capture
                        .task()
                        .and_then(|t| state.manager.get_task(&t.id).ok())
                        .is_none_or(|t| matches!(t.status, TaskStatus::Failed(_)))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            });
        }
        finish(&state, plan, &capture, response)
    })
    .await
    .unwrap_or_else(|_| unavailable())
}
fn complete(state: &AppState, plan: &Plan, capture: &Capture) -> Option<Record> {
    let task = state.manager.get_task(&capture.task()?.id).ok()?;
    if !state.manager.ha_log()?.task_published(&task).ok()? {
        return None;
    }
    let mut record = capture.reply();
    record.received = task.received_documents;
    let cache = &state.idempotency_cache.retry_adoption.1;
    let mut runtime = cache.state.lock().unwrap();
    runtime
        .ledger
        .insert(task.ha_source_seq()?, record.clone())
        .ok()?;
    runtime.remove_pending(&record.key);
    account(state, plan, capture, &record);
    Some(record)
}
async fn recovered_reply(
    state: &AppState,
    plan: Plan,
    record: Record,
    capture: Option<Arc<Capture>>,
    seq: u64,
    context: &flapjack::index::ha_log::HaIndexContext,
    deadline: tokio::time::Instant,
) -> Response {
    let log = state.manager.ha_log().unwrap();
    if wait_published(log, context, seq, deadline).await.is_err() {
        return plan.error_response(record.number, FlapjackError::WriteAckTimeout);
    }
    let manager = state.manager.clone();
    let recovered = context.clone();
    let number = record.number;
    if !matches!(
        load::work(
            move || flapjack::index::ha_log::task_numbers::repair_retry_task(
                &manager, &recovered, number, seq
            )
        )
        .await,
        Ok(Ok(()))
    ) {
        return plan.error_response(record.number, FlapjackError::WriteAckTimeout);
    }
    if let Some(capture) = capture {
        account(state, &plan, &capture, &record);
        let cache = &state.idempotency_cache.retry_adoption.1;
        if let Some(mut runtime) = load::lock_until(&cache.state, deadline).await {
            if runtime
                .pending
                .get(&record.key)
                .is_some_and(|current| Arc::ptr_eq(current, &capture))
            {
                runtime.remove_pending(&record.key);
            }
        }
    }
    reply(plan, record)
}
fn account(state: &AppState, plan: &Plan, capture: &Capture, record: &Record) {
    if capture
        .task()
        .is_some_and(|t| t.numeric_id == record.number)
        && capture.account_once()
    {
        let counter = state
            .usage_counters
            .entry(record.index.clone())
            .or_default();
        let order = std::sync::atomic::Ordering::Relaxed;
        counter
            .documents_indexed_total
            .fetch_add(plan.indexed, order);
        counter.documents_deleted_total.fetch_add(
            if matches!(plan.kind, Kind::DeleteQuery) {
                record.received as u64
            } else {
                plan.deleted
            },
            order,
        );
    }
}
fn finish(state: &AppState, plan: Plan, capture: &Capture, response: Response) -> Response {
    if response.status().is_success() && capture.task().is_some() {
        let mut record = capture.reply();
        if let Some(task) = capture
            .task()
            .and_then(|t| state.manager.get_task(&t.id).ok())
        {
            record.received = task.received_documents;
        }
        account(state, &plan, capture, &record);
        reply(plan, record)
    } else {
        response
    }
}

/// Skip only proven operation numbers; preserve generated IDs and original reply order.
async fn resume(
    request: Request,
    ids: &[String],
    seen: &std::collections::BTreeMap<u32, u64>,
) -> Option<Request> {
    let (mut parts, body) = request.into_parts();
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    let bytes = to_bytes(body, usize::MAX).await.ok()?;
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let legacy = value.get("requests").is_none();
    let ops = value
        .get_mut(if legacy { "documents" } else { "requests" })?
        .as_array_mut()?;
    if ops.len() != ids.len() {
        return None;
    }
    let mut remaining = Vec::new();
    for (position, (mut op, id)) in std::mem::take(ops).into_iter().zip(ids).enumerate() {
        if seen.contains_key(&(position as u32)) {
            continue;
        }
        let body = if legacy { &mut op } else { op.get_mut("body")? };
        body.as_object_mut()?
            .insert("objectID".into(), serde_json::json!(id));
        remaining.push(op);
    }
    *ops = remaining;
    Some(Request::from_parts(
        parts,
        Body::from(serde_json::to_vec(&value).ok()?),
    ))
}

#[cfg(test)]
#[path = "retry_cold_tests.rs"]
mod cold_tests;
