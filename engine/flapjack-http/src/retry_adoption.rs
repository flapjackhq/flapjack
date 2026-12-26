//! Join a disconnected HA document sender's existing task, never a live write.
#[cfg(test)]
#[path = "retry_replay_tests.rs"]
mod retry_results_tests;

#[path = "retry_durable.rs"]
mod durable;
use crate::{
    auth::{ApiKey, AuthenticatedAppId},
    dto::AddDocumentsResponse,
    handlers::{objects, AppState},
};
use axum::{
    body::{to_bytes, Body},
    extract::{MatchedPath, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
    Json, RequestExt,
};
use flapjack::{
    types::{TaskInfo, TaskStatus},
    FlapjackError, IndexManager,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

type Key = [u8; 32];
type Epoch = (uuid::Uuid, u64);
const LIMIT: usize = 1024;
const RETENTION: Duration = Duration::from_secs(30);
const MAX_ERAS: usize = flapjack::index::ha_log::task_numbers::retry_results::MAX_ENTRIES;
const NO_ERA: u64 = u64::MAX;
fn enabled() -> bool {
    std::env::var("FLAPJACK_HA_RETRY_RESULTS").as_deref() == Ok("1")
}
#[derive(Default)]
pub(crate) struct Cache(Mutex<CacheState>, durable::Durable);
#[derive(Default)]
struct CacheState {
    era: u64,
    next: u64,
    eras: HashMap<String, u64>,
    indexes: HashMap<String, IndexEntries>,
}
pub(crate) struct Promotion(Arc<Cache>, String);
impl Drop for Promotion {
    fn drop(&mut self) {
        self.0.reset(&self.1);
    }
}
struct IndexEntries {
    epoch: Epoch,
    entries: Vec<Entry>,
}
struct Entry {
    key: Key,
    task: String,
    abandoned: bool,
    observing: bool,
    finished: Option<Instant>,
}
impl CacheState {
    fn era(&self, index: &str) -> u64 {
        if enabled() {
            // Zero is never issued ON, so an unregistered scope cannot validate.
            self.eras.get(index).copied().unwrap_or_default()
        } else {
            self.era
        }
    }
    fn issue(&mut self, index: &str) -> Option<u64> {
        if let Some(era) = self.eras.get(index) {
            return Some(*era);
        }
        if self.eras.len() >= MAX_ERAS {
            return None;
        }
        let next = self.next.checked_add(1).filter(|n| *n != NO_ERA)?;
        self.next = next;
        self.eras.insert(index.to_owned(), next);
        Some(next)
    }
}
impl Cache {
    fn era(&self, index: &str) -> u64 {
        if enabled() {
            self.0
                .lock()
                .ok()
                .and_then(|mut state| state.issue(index))
                .unwrap_or(NO_ERA)
        } else {
            self.0.lock().map(|state| state.era).unwrap_or_default()
        }
    }
    fn reset(&self, index: &str) {
        let protected = enabled();
        if let Ok(mut state) = self.0.lock() {
            if protected {
                state.eras.remove(index);
                let _ = state.issue(index); // Missing epochs cannot validate old scopes.
                state.indexes.remove(index);
            } else {
                state.era = state.era.wrapping_add(1);
                state.indexes.clear();
            }
        }
        if protected {
            self.1.invalidate(index);
        }
    }
    pub(crate) fn promotion(self: &Arc<Self>, index: &str) -> Promotion {
        self.reset(index);
        Promotion(self.clone(), index.to_owned())
    }
    fn forget(&self, index: &str) {
        let protected = enabled();
        if let Ok(mut state) = self.0.lock() {
            state.indexes.remove(index);
            if protected {
                state.eras.remove(index);
            }
        }
        if protected {
            self.1.invalidate(index);
        }
    }
    fn current(&self, index: &str, epoch: Epoch) {
        if let Ok(mut state) = self.0.lock() {
            if state.era(index) != epoch.1 {
                return;
            }
            let all = &mut state.indexes;
            if all.get(index).is_some_and(|v| v.epoch != epoch) {
                all.remove(index);
            }
        }
    }
    fn candidate(&self, index: &str, epoch: Epoch, key: Key, now: Instant) -> Option<String> {
        let mut state = self.0.lock().ok()?;
        if state.era(index) != epoch.1 {
            return None;
        }
        let all = &mut state.indexes;
        let current = all.get_mut(index)?;
        if current.epoch != epoch {
            return None;
        }
        let entries = &mut current.entries;
        entries.retain(|e| {
            e.finished
                .is_none_or(|at| now.duration_since(at) < RETENTION)
        });
        if entries.iter().any(|e| e.key == key && !e.abandoned) {
            return None;
        }
        let candidate = entries
            .iter_mut()
            .find(|e| e.key == key && e.abandoned)
            .map(|e| {
                e.abandoned = false;
                e.task.clone()
            });
        if entries.is_empty() {
            all.remove(index);
        }
        candidate
    }
    fn insert(&self, index: &str, epoch: Epoch, key: Key, task: &str) -> bool {
        let Ok(mut state) = self.0.lock() else {
            return false;
        };
        if state.era(index) != epoch.1 {
            return false;
        }
        let all = &mut state.indexes;
        if all.values().map(|v| v.entries.len()).sum::<usize>() >= LIMIT {
            return false;
        }
        let entries = all.entry(index.to_owned()).or_insert_with(|| IndexEntries {
            epoch,
            entries: Vec::new(),
        });
        if entries.epoch != epoch {
            return false;
        }
        entries.entries.push(Entry {
            key,
            task: task.to_owned(),
            abandoned: false,
            observing: false,
            finished: None,
        });
        true
    }
    fn abandon(&self, index: &str, task: &str) -> bool {
        let Ok(mut state) = self.0.lock() else {
            return false;
        };
        let all = &mut state.indexes;
        let Some(entry) = all
            .get_mut(index)
            .and_then(|v| v.entries.iter_mut().find(|e| e.task == task))
        else {
            return false;
        };
        entry.abandoned = true;
        let start_observer = !entry.observing;
        entry.observing = true;
        start_observer
    }
    fn remove(&self, index: &str, task: &str) -> bool {
        let Ok(mut state) = self.0.lock() else {
            return false;
        };
        let all = &mut state.indexes;
        let Some(entries) = all.get_mut(index) else {
            return false;
        };
        let before = entries.entries.len();
        entries.entries.retain(|e| e.task != task);
        let removed = before != entries.entries.len();
        if entries.entries.is_empty() {
            all.remove(index);
        }
        removed
    }
    fn observe(&self, index: &str, task: &str, terminal: bool, now: Instant) -> bool {
        let Ok(mut state) = self.0.lock() else {
            return false;
        };
        let all = &mut state.indexes;
        let Some(entry) = all
            .get_mut(index)
            .and_then(|v| v.entries.iter_mut().find(|e| e.task == task))
        else {
            return false;
        };
        if terminal {
            entry.finished.get_or_insert(now);
        }
        if entry
            .finished
            .is_some_and(|at| now.duration_since(at) >= RETENTION)
        {
            drop(state);
            self.remove(index, task);
            return false;
        }
        true
    }
}
struct Scope {
    cache: Arc<Cache>,
    manager: Weak<IndexManager>,
    index: String,
    epoch: Epoch,
    key: Key,
    task: Mutex<Option<String>>,
}
tokio::task_local! {static REQUEST:Arc<Scope>;}
struct Guard {
    scope: Arc<Scope>,
    observed: bool,
}
impl Drop for Guard {
    fn drop(&mut self) {
        let Some(task) = self.scope.task.lock().ok().and_then(|v| v.clone()) else {
            return;
        };
        if self.observed {
            self.scope.cache.remove(&self.scope.index, &task);
            return;
        }
        if !self.scope.cache.abandon(&self.scope.index, &task) {
            return;
        }
        let scope = self.scope.clone();
        // Only abandoned callers need an observer. No request/response body or
        // strong engine owner survives; eviction also stops this bounded observer.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            scope.cache.remove(&scope.index, &task);
            return;
        };
        runtime.spawn(async move {
            loop {
                let Some(manager) = scope.manager.upgrade() else {
                    return;
                };
                if manager.ha_log().is_none_or(|log| {
                    log.admit(&scope.index).is_err()
                        || log
                            .index_context(&scope.index)
                            .is_none_or(|context| context.generation() != scope.epoch.0)
                }) {
                    scope.cache.remove(&scope.index, &task);
                    return;
                }
                let Ok(info) = manager.get_task(&task) else {
                    scope.cache.remove(&scope.index, &task);
                    return;
                };
                let terminal = match info.status {
                    TaskStatus::Failed(_) => true,
                    TaskStatus::Succeeded => manager
                        .ha_log()
                        .is_some_and(|log| log.task_published(&info).unwrap_or(false)),
                    _ => false,
                };
                if !scope
                    .cache
                    .observe(&scope.index, &task, terminal, Instant::now())
                {
                    return;
                }
                drop(manager);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
    }
}
/// Called immediately after the request's whole-task admission, before waiting.
pub(crate) fn track(task: &TaskInfo) {
    crate::latency_middleware::write_admitted(task);
    let _ = REQUEST.try_with(|scope| {
        if scope
            .cache
            .insert(&scope.index, scope.epoch, scope.key, &task.id)
        {
            if let Ok(mut slot) = scope.task.lock() {
                *slot = Some(task.id.clone());
            }
        }
    });
}
fn fingerprint(
    app: &str,
    identity: impl AsRef<[u8]>,
    method: &str,
    target: &str,
    body: &[u8],
) -> Key {
    let mut hash = Sha256::new();
    for part in [
        app.as_bytes(),
        identity.as_ref(),
        method.as_bytes(),
        target.as_bytes(),
        body,
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}
#[derive(Clone, Copy)]
enum Kind {
    Batch,
    Auto,
    Put,
    Partial,
    Delete,
    DeleteQuery,
}
#[derive(Clone)]
struct Plan {
    kind: Kind,
    ids: Vec<String>,
    generated: Vec<usize>,
    indexed: u64,
    deleted: u64,
    task_aware: bool,
}
impl Plan {
    fn new(kind: Kind, object: Option<String>, bytes: &[u8]) -> Option<Self> {
        if matches!(kind, Kind::Delete) {
            return Some(Self {
                kind,
                ids: vec![object?],
                generated: Vec::new(),
                indexed: 0,
                deleted: 1,
                task_aware: true,
            });
        }
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        if matches!(kind, Kind::Batch) {
            let objects::batch::RetryMetadata {
                ids,
                indexed,
                deleted,
                task_aware,
                generated,
            } = objects::batch::retry_metadata(value)?;
            return Some(Self {
                kind,
                ids,
                generated,
                indexed,
                deleted,
                task_aware,
            });
        }
        let mut body = value.as_object()?.clone();
        let generated = if matches!(kind, Kind::Auto)
            && flapjack::types::Document::object_id_value(body.get("objectID"))
                .ok()?
                .is_none()
        {
            vec![0]
        } else {
            Vec::new()
        };
        let id = match kind {
            Kind::Auto => {
                let explicit = flapjack::types::Document::object_id_value(body.get("objectID"))
                    .ok()?
                    .map(std::borrow::Cow::into_owned);
                body.remove("objectID");
                explicit.unwrap_or_else(|| objects::auto_id_from_body(body.iter()))
            }
            Kind::Put | Kind::Partial => object?,
            Kind::DeleteQuery => String::new(),
            _ => unreachable!(),
        };
        Some(Self {
            kind,
            ids: vec![id],
            generated,
            indexed: u64::from(matches!(kind, Kind::Auto | Kind::Put)),
            deleted: 0,
            task_aware: !matches!(kind, Kind::Auto),
        })
    }
    fn error_response(&self, task: i64, error: FlapjackError) -> Response {
        if self.task_aware || error.write_outcome_is_unknown() {
            objects::retry_task_error(
                task,
                error,
                matches!(self.kind, Kind::Batch | Kind::Partial),
            )
        } else {
            error.into_response()
        }
    }

    fn response(self, task: i64) -> Response {
        self.response_at(task, chrono::Utc::now().to_rfc3339())
    }
    fn response_at(self, task: i64, now: String) -> Response {
        match self.kind {
            Kind::Batch => Json(AddDocumentsResponse::Algolia {
                task_id: task,
                object_ids: self.ids,
            })
            .into_response(),
            Kind::Auto => (
                axum::http::StatusCode::CREATED,
                Json(serde_json::json!({"taskID":task,"objectID":self.ids[0],"createdAt":now})),
            )
                .into_response(),
            Kind::Put | Kind::Partial => {
                Json(serde_json::json!({"taskID":task,"objectID":self.ids[0],"updatedAt":now}))
                    .into_response()
            }
            Kind::Delete | Kind::DeleteQuery => {
                Json(serde_json::json!({"taskID":task,"deletedAt":now})).into_response()
            }
        }
    }
}
pub(crate) fn usage_delta(value: u64) -> u64 {
    flapjack::index::ha_log::task_numbers::retry_results::Capture::accounting_delta(value)
}
pub(crate) async fn middleware(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(log) = state.manager.ha_log() else {
        return next.run(request).await;
    };
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    let kind = match (request.method().as_str(), route) {
        ("POST", Some("/1/indexes/:indexName/batch")) => Kind::Batch,
        ("POST", Some("/1/indexes/:indexName")) => Kind::Auto,
        ("PUT", Some("/1/indexes/:indexName/:objectID")) => Kind::Put,
        ("POST" | "PUT", Some("/1/indexes/:indexName/:objectID/partial")) => Kind::Partial,
        ("DELETE", Some("/1/indexes/:indexName/:objectID")) => Kind::Delete,
        ("POST", Some("/1/indexes/:indexName/deleteByQuery")) => Kind::DeleteQuery,
        _ => return next.run(request).await,
    };
    if request
        .headers()
        .contains_key(crate::idempotency::IDEMPOTENCY_HEADER)
    {
        return next.run(request).await;
    }
    let deadline = enabled().then(|| log.write_deadline());
    let request_id = if deadline.is_some() {
        match durable::identity(&request) {
            Ok(id) => id,
            Err(message) => {
                return crate::error_response::json_error(
                    axum::http::StatusCode::BAD_REQUEST,
                    message,
                )
            }
        }
    } else {
        None
    };
    let object = request
        .uri()
        .path()
        .split('/')
        .nth(4)
        .and_then(|v| urlencoding::decode(v).ok())
        .map(|v| v.into_owned());
    let index = request
        .uri()
        .path()
        .split('/')
        .nth(3)
        .and_then(|v| urlencoding::decode(v).ok())
        .map(|v| v.into_owned());
    let Some(index) = index.filter(|v| v != "*" && log.contains_index(v)) else {
        return next.run(request).await;
    };
    let (Some(app), Some(identity)) = (
        request.extensions().get::<AuthenticatedAppId>(),
        request.extensions().get::<ApiKey>(),
    ) else {
        return next.run(request).await;
    };
    let app = app.0.clone();
    let mut principal = Sha256::new();
    principal.update(identity.hash.as_bytes());
    if let Some(key) = request.headers().get("x-algolia-api-key") {
        principal.update(key.as_bytes());
    }
    let identity: Key = principal.finalize().into();
    let cache = state.idempotency_cache.retry_adoption.clone();
    if crate::ha_log::admit_document_index(&state.manager, &index).is_err() {
        cache.forget(&index);
        return next.run(request).await;
    }
    let Some(context) = log.index_context(&index) else {
        return next.run(request).await;
    };
    let epoch = (context.generation(), cache.era(&index));
    cache.current(&index, epoch);
    let (mut parts, body) = request.with_limited_body().into_parts();
    let deadline = deadline.filter(|_| request_id.is_some());
    if let Some(deadline) = deadline {
        parts.extensions.insert(durable::RequestDeadline(deadline));
    }
    let bytes = match durable::read_body(body, deadline).await {
        Some(Ok(bytes)) => bytes,
        None => return durable::deadline_expired(),
        Some(Err(error)) => {
            // Preserve the original extractor's body/limit rejection.
            let body = Body::from_stream(tokio_stream::once(Err::<axum::body::Bytes, _>(error)));
            return next.run(Request::from_parts(parts, body)).await;
        }
    };
    let target = request_id
        .as_ref()
        .map(|(_, target)| target.clone())
        .unwrap_or_else(|| parts.uri.to_string());
    let key = fingerprint(
        &app,
        if request_id.is_some() {
            [0; 32]
        } else {
            identity
        },
        parts.method.as_str(),
        &target,
        &bytes,
    );
    let retry_key = request_id.map(|(id, _)| {
        hex::encode(fingerprint(
            &app,
            b"request-id",
            &format!("{index}/{}", context.registration().identity),
            &id,
            &key,
        ))
    });
    // Metadata never merges a partial update or reruns delete-by-query selection.
    // First admission still passes the normal write validation in its handler.
    let metadata = Plan::new(kind, object, &bytes);
    let request = Request::from_parts(parts, Body::from(bytes));
    let Some(plan) = metadata else {
        return next.run(request).await;
    };
    if let Some(retry_key) = retry_key {
        return durable::run(
            state,
            index,
            retry_key,
            hex::encode(key),
            plan,
            request,
            next,
        )
        .await;
    }
    let scope = Arc::new(Scope {
        cache,
        manager: Arc::downgrade(&state.manager),
        index,
        epoch,
        key,
        task: Mutex::new(None),
    });
    let mut guard = Guard {
        scope: scope.clone(),
        observed: false,
    };
    if let Some(task_id) = scope
        .cache
        .candidate(&scope.index, epoch, key, Instant::now())
    {
        if let Ok(task) = state.manager.get_task(&task_id) {
            crate::latency_middleware::write_adopted(&task);
            *scope.task.lock().expect("new request scope") = Some(task_id.clone());
            let result = state.manager.wait_for_write_durable(&task_id).await;
            let observed = scope.cache.remove(&scope.index, &task_id);
            guard.observed = true;
            if let Err(error) = result {
                return plan.error_response(task.numeric_id, error);
            }
            if observed {
                let counter = state.usage_counters.entry(scope.index.clone()).or_default();
                counter
                    .documents_indexed_total
                    .fetch_add(plan.indexed, std::sync::atomic::Ordering::Relaxed);
                counter.documents_deleted_total.fetch_add(
                    if matches!(plan.kind, Kind::DeleteQuery) {
                        task.received_documents as u64
                    } else {
                        plan.deleted
                    },
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            return plan.response(task.numeric_id);
        }
        scope.cache.remove(&scope.index, &task_id);
    }
    let response = REQUEST.scope(scope, next.run(request)).await;
    guard.observed = true;
    response
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{EnvLockGuard, EnvVarRestoreGuard, ENV_MUTEX};
    fn legacy_mode() -> (EnvVarRestoreGuard, EnvLockGuard) {
        let lock = ENV_MUTEX.lock().unwrap();
        let flag = EnvVarRestoreGuard::remove("FLAPJACK_HA_RETRY_RESULTS");
        (flag, lock)
    }
    fn epoch(n: u64) -> Epoch {
        (uuid::Uuid::from_u128(n as u128), 0)
    }
    #[test]
    fn only_disconnected_senders_can_be_adopted_and_observation_removes_them() {
        let _mode = legacy_mode();
        let cache = Cache::default();
        let now = Instant::now();
        assert!(cache.insert("docs", epoch(1), [1; 32], "first"));
        assert!(cache.candidate("docs", epoch(1), [1; 32], now).is_none());
        assert!(cache.insert("docs", epoch(1), [1; 32], "second"));
        cache.abandon("docs", "first");
        assert!(cache.candidate("docs", epoch(1), [1; 32], now).is_none());
        cache.abandon("docs", "second");
        assert_eq!(
            cache.candidate("docs", epoch(1), [1; 32], now).as_deref(),
            Some("first")
        );
        cache.remove("docs", "first");
        cache.remove("docs", "second");
        assert!(cache.candidate("docs", epoch(1), [1; 32], now).is_none());
    }
    #[test]
    fn finished_orphans_expire_and_takeover_discards_old_tasks() {
        let _mode = legacy_mode();
        let cache = Cache::default();
        let now = Instant::now();
        cache.insert("docs", epoch(1), [1; 32], "old");
        cache.abandon("docs", "old");
        cache.observe("docs", "old", true, now);
        assert!(cache
            .candidate("docs", epoch(1), [1; 32], now + Duration::from_secs(29))
            .is_some());
        cache.abandon("docs", "old");
        assert!(cache
            .candidate("docs", epoch(1), [1; 32], now + RETENTION)
            .is_none());
        cache.insert("docs", epoch(1), [1; 32], "other");
        cache.abandon("docs", "other");
        cache.current("docs", epoch(2));
        assert!(cache.candidate("docs", epoch(1), [1; 32], now).is_none());
    }
    #[test]
    fn capacity_does_not_evict_live_writes_and_identity_includes_exact_envelope() {
        let _mode = legacy_mode();
        let cache = Cache::default();
        for n in 0..LIMIT {
            assert!(cache.insert("docs", epoch(1), [1; 32], &n.to_string()));
        }
        assert!(!cache.insert("docs", epoch(1), [2; 32], "overflow"));
        let base = fingerprint("app", "key", "POST", "/a?x=1", b"{}");
        for other in [
            fingerprint("other", "key", "POST", "/a?x=1", b"{}"),
            fingerprint("app", "other", "POST", "/a?x=1", b"{}"),
            fingerprint("app", "key", "PUT", "/a?x=1", b"{}"),
            fingerprint("app", "key", "POST", "/b?x=1", b"{}"),
            fingerprint("app", "key", "POST", "/a?x=2", b"{}"),
            fingerprint("app", "key", "POST", "/a?x=1", b" {} "),
        ] {
            assert_ne!(base, other);
        }
    }
    #[test]
    fn an_adopted_sender_is_live_until_it_disconnects_again() {
        let _mode = legacy_mode();
        let cache = Cache::default();
        let now = Instant::now();
        cache.insert("docs", epoch(1), [1; 32], "original");
        assert!(cache.abandon("docs", "original"));
        assert_eq!(
            cache.candidate("docs", epoch(1), [1; 32], now).as_deref(),
            Some("original")
        );
        assert!(cache.candidate("docs", epoch(1), [1; 32], now).is_none());
        // One completion observer per task, including repeated cancellations.
        assert!(!cache.abandon("docs", "original"));
        assert_eq!(
            cache.candidate("docs", epoch(1), [1; 32], now).as_deref(),
            Some("original")
        );
    }
    #[tokio::test]
    async fn review_timeout_adopted_patch_rejection_has_no_task_id() {
        let bodies = [
            serde_json::json!({"requests":[{"action":"partialUpdateObject","createIfNotExists":false,"body":{"objectID":"existing","counter":{"_operation":"Increment","value":1}}}]}),
            serde_json::json!({"requests":[{"action":"deleteObject","body":{"objectID":"other"}},{"action":"partialUpdateObjectNoCreate","body":{"objectID":"existing","counter":{"_operation":"Increment","value":1}}}]}),
        ];
        let mut plans: Vec<_> = bodies
            .iter()
            .map(|body| Plan::new(Kind::Batch, None, &serde_json::to_vec(body).unwrap()).unwrap())
            .collect();
        plans.push(
            Plan::new(
                Kind::Partial,
                Some("existing".into()),
                br#"{"counter":{"_operation":"Increment","value":1}}"#,
            )
            .unwrap(),
        );
        for plan in plans {
            let error = FlapjackError::InvalidDocument("merged record was rejected".into());
            let response = plan.error_response(17, error.clone());
            let original = error.into_response();
            assert_eq!(response.status(), original.status());
            assert_eq!(
                crate::test_helpers::body_json(response).await,
                crate::test_helpers::body_json(original).await
            );
        }
    }

    #[tokio::test]
    async fn review_timeout_adopted_auto_id_timeout_keeps_task() {
        let plan = Plan::new(Kind::Auto, None, br#"{"marker":"accepted"}"#).unwrap();
        let response = plan.error_response(17, FlapjackError::WriteAckTimeout);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            response
                .headers()
                .get("x-flapjack-write-ambiguous")
                .unwrap(),
            "true"
        );
        assert!(response.headers().get("retry-after").is_none());
        assert_eq!(crate::test_helpers::body_json(response).await["taskID"], 17);
    }

    #[test]
    fn retry_batch_response_keeps_ids_and_usage_for_every_original_operation() {
        let body = serde_json::json!({"requests":[
            {"action":"addObject","body":{"objectID":"a","x":1}},
            {"action":"partialUpdateObject","body":{"objectID":"a","counter":{"_operation":"Increment","value":1}}},
            {"action":"deleteObject","body":{"objectID":"a"}},
            {"action":"addObject","body":{"x":2}},
            {"action":"addObject","body":{"x":2}}
        ]});
        let plan = Plan::new(Kind::Batch, None, &serde_json::to_vec(&body).unwrap()).unwrap();
        assert_eq!(&plan.ids[..3], &["a", "a", "a"]);
        assert_eq!(plan.ids[4], format!("{}_1", plan.ids[3]));
        assert_eq!((plan.indexed, plan.deleted, plan.task_aware), (4, 1, true));
        for (action, create, task_aware) in [
            ("addObject", true, false),
            ("partialUpdateObject", true, false),
            ("partialUpdateObjectNoCreate", true, true),
            ("partialUpdateObject", false, true),
        ] {
            let body = serde_json::json!({"requests":[
                {"action":"deleteObject","body":{"objectID":"a"}},
                {"action":action,"createIfNotExists":create,"body":{"objectID":"a","x":1}}
            ]});
            let plan = Plan::new(Kind::Batch, None, &serde_json::to_vec(&body).unwrap()).unwrap();
            assert_eq!(plan.task_aware, task_aware, "{action}/{create}");
        }
    }
    /// A replayed generated-id save names the record the server stored: the
    /// plan is checked against the objectID the save handler wrote.
    #[tokio::test]
    async fn retry_of_generated_id_save_names_the_stored_record() {
        use tower::ServiceExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let mut state = crate::test_helpers::TestStateBuilder::new(&tmp).build();
        state.metrics_state = None;
        let state = Arc::new(state);
        let app = crate::router::app_id_layer(
            axum::Router::new()
                .route(
                    "/1/indexes/:indexName",
                    axum::routing::post(objects::add_record_auto_id),
                )
                .with_state(Arc::clone(&state)),
        );
        for body in [
            serde_json::json!({"id":"k","t":1}),
            serde_json::json!({"objectID":12,"t":1}),
        ] {
            let bytes = serde_json::to_vec(&body).unwrap();
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/1/indexes/docs")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(bytes.clone()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert!(response.status().is_success(), "{body}");
            let saved = crate::test_helpers::body_json(response).await;
            let stored = saved["objectID"].as_str().unwrap().to_owned();
            assert!(
                state
                    .manager
                    .get_document("docs", &stored)
                    .unwrap()
                    .is_some(),
                "{body}: `{stored}` must be stored"
            );
            let plan = Plan::new(Kind::Auto, None, &bytes).unwrap();
            assert_eq!(plan.ids, vec![stored], "{body}");
            assert!(
                !plan.task_aware,
                "non-timeout auto errors keep their original response policy"
            );
            let response = plan.error_response(17, FlapjackError::WriteAckTimeout);
            assert_eq!(
                response
                    .headers()
                    .get("x-flapjack-write-ambiguous")
                    .unwrap(),
                "true"
            );
            assert!(response.headers().get("retry-after").is_none());
            assert_eq!(
                crate::test_helpers::body_json(response).await["taskID"],
                17,
                "a generated-ID save's adopted timeout must retain its task"
            );
            let refusal = plan.error_response(17, FlapjackError::WriteNotApplied);
            assert_eq!(refusal.headers().get("retry-after").unwrap(), "1");
            assert!(refusal
                .headers()
                .get("x-flapjack-write-ambiguous")
                .is_none());
            assert!(crate::test_helpers::body_json(refusal)
                .await
                .get("taskID")
                .is_none());
        }
    }
    #[test]
    fn promotion_entry_and_drop_discard_old_and_intervening_scopes() {
        let _mode = legacy_mode();
        let cache = Arc::new(Cache::default());
        let before = (uuid::Uuid::nil(), cache.era("docs"));
        assert!(cache.insert("docs", before, [1; 32], "before"));
        let promotion = cache.promotion("docs");
        assert!(!cache.insert("docs", before, [1; 32], "late-before"));
        let during = (uuid::Uuid::nil(), cache.era("docs"));
        assert!(cache.insert("docs", during, [1; 32], "during"));
        drop(promotion); // Includes a canceled promotion handler.
        assert!(!cache.insert("docs", during, [1; 32], "late-during"));
        let after = (uuid::Uuid::nil(), cache.era("docs"));
        assert!(cache
            .candidate("docs", after, [1; 32], Instant::now())
            .is_none());
        assert!(cache.insert("docs", after, [1; 32], "after"));
    }
    #[test]
    fn promotion_of_a_preserves_b_disconnected_scope_and_epoch() {
        let _env = ENV_MUTEX.lock().unwrap();
        let _mode = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1");
        let cache = Arc::new(Cache::default());
        let before = (uuid::Uuid::nil(), cache.era("b"));
        let a_before = (uuid::Uuid::nil(), cache.era("a"));
        assert!(cache.insert("a", a_before, [1; 32], "a-before"));
        assert!(cache.insert("b", before, [2; 32], "b-before"));
        assert!(cache.abandon("b", "b-before"));
        let promotion = cache.promotion("a");
        assert_eq!(
            cache
                .candidate("b", before, [2; 32], Instant::now())
                .as_deref(),
            Some("b-before"),
            "promotion of A discarded B's disconnected save"
        );
        assert!(!cache.insert("a", a_before, [1; 32], "a-late"));
        drop(promotion);
        assert!(
            cache.insert("b", before, [3; 32], "b-after"),
            "promotion Drop advanced B's epoch"
        );
    }
}
