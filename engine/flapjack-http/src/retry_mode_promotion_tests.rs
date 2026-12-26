//! Exercise main's OFF promotion contract and the protected epoch boundaries.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use wiremock::{Mock, ResponseTemplate};

fn mode(protected: bool) -> EnvVarRestoreGuard {
    if protected {
        EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1")
    } else {
        EnvVarRestoreGuard::remove("FLAPJACK_HA_RETRY_RESULTS")
    }
}
fn increment() -> Value {
    json!({"requests":[{"action":"partialUpdateObject","body":{
        "objectID":"one","count":{"_operation":"Increment","value":1}}}]})
}
async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    let response = crate::test_helpers::send_request_with_headers(
        app,
        Method::GET,
        path,
        None,
        &[
            ("x-algolia-application-id", "flapjack"),
            ("x-algolia-api-key", "cold-test-admin"),
        ],
        None,
    )
    .await;
    (
        response.status(),
        crate::test_helpers::body_json(response).await,
    )
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_off_promotion_matches_main_on_replays_one_effect() {
    let _env = ENV_MUTEX.lock().unwrap();
    let off = lost_sender(false).await;
    let on = lost_sender(true).await;
    assert_eq!(on.2, 1, "ON must apply the admitted increment once");
    assert_eq!(on.0, on.1, "ON must keep the original task");
    assert_eq!(
        off.2, 2,
        "OFF must match main's second increment after A promotion"
    );
    assert_ne!(
        off.0, off.1,
        "OFF must match main's new task after A promotion"
    );
}
async fn lost_sender(protected: bool) -> (i64, i64, i64) {
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let _mode = mode(protected);
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture_with_budget(&root, Duration::from_secs(10)).await;
    let seed = send(
        &app,
        "/1/indexes/fast/batch",
        None,
        json!({"requests":[{"action":"addObject","body":{"objectID":"one","count":0}}]}),
    )
    .await;
    assert_eq!(seed.0, StatusCode::OK);
    let seen = Arc::new(AtomicBool::new(false));
    let signal = seen.clone();
    let released = Arc::new(AtomicBool::new(false));
    let active = released.clone();
    Mock::given(move |r: &wiremock::Request| {
        !active.load(Ordering::Acquire)
            && r.method.as_str() == "PUT"
            && r.url.path().contains("cold-fast")
            && serde_json::from_slice::<Value>(&r.body)
                .ok()
                .is_some_and(|v| v["entries"].is_array())
    })
    .respond_with(move |_: &wiremock::Request| {
        signal.store(true, Ordering::Release);
        ResponseTemplate::new(503).set_delay(Duration::from_secs(2))
    })
    .with_priority(1)
    .mount(&store)
    .await;
    let sending = app.clone();
    let sender = tokio::spawn(async move {
        send(
            &sending,
            "/1/indexes/fast/batch",
            Some("lost-sender"),
            increment(),
        )
        .await
    });
    let task = tokio::time::timeout(
        Duration::from_secs(5),
        admitted(&state, &seen, protected, seed.1["taskID"].as_i64().unwrap()),
    )
    .await
    .expect("B must be admitted and tracked before disconnect");
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    released.store(true, Ordering::Release);
    tokio::time::timeout(
        Duration::from_secs(10),
        state.manager.wait_for_write_durable(&task.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(get(&app, "/1/indexes/fast/one").await.1["count"], 1);
    let promotion = send(
        &app,
        "/internal/ha/promote",
        None,
        json!({"tenant_id":"docs","promotion_number":1}),
    )
    .await;
    assert_eq!(promotion.0, StatusCode::OK);
    let retry = send(
        &app,
        "/1/indexes/fast/batch",
        Some("lost-sender"),
        increment(),
    )
    .await;
    let document = get(&app, "/1/indexes/fast/one").await;
    let number = retry.1["taskID"].as_i64().unwrap();
    let polled = get(&app, &format!("/1/indexes/fast/task/{number}")).await;
    state.manager.graceful_shutdown().await;
    assert_eq!(retry.0, StatusCode::OK);
    assert_eq!(document.0, StatusCode::OK);
    assert_eq!(polled.0, StatusCode::OK);
    assert_eq!(polled.1["status"], "published");
    (
        task.numeric_id,
        number,
        document.1["count"].as_i64().unwrap(),
    )
}
async fn admitted(state: &AppState, seen: &AtomicBool, protected: bool, after: i64) -> TaskInfo {
    loop {
        if let Some(task) = state
            .manager
            .tenant_tasks_snapshot_for_test("fast")
            .into_iter()
            .filter(|t| t.numeric_id > after)
            .max_by_key(|t| t.numeric_id)
        {
            let cache = &state.idempotency_cache.retry_adoption;
            let tracked = if protected {
                cache
                    .1
                    .state
                    .lock()
                    .unwrap()
                    .pending
                    .values()
                    .any(|c| c.task().is_some_and(|t| t.id == task.id))
            } else {
                cache
                    .0
                    .lock()
                    .unwrap()
                    .indexes
                    .get("fast")
                    .is_some_and(|v| v.entries.iter().any(|e| e.task == task.id))
            };
            if seen.load(Ordering::Acquire) && tracked {
                return task;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_bootstrap_cannot_hide_a_capture_from_promotion_drop() {
    let _env = ENV_MUTEX.lock().unwrap();
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture(&root).await;
    let cache = state.idempotency_cache.retry_adoption.clone();
    let generation = state
        .manager
        .ha_log()
        .unwrap()
        .index_context("docs")
        .unwrap()
        .generation();
    assert!(cache
        .1
        .state
        .lock()
        .unwrap()
        .remember_epoch("docs", (generation, cache.era("docs"))));
    let promotion = cache.promotion("docs");
    let mut record = expired(300);
    record.index = "docs".into();
    record.expires = now_ms() + RETENTION_MS;
    record.generated = Some(Vec::new());
    record.set_operations(&["one".into()], &Default::default());
    let key = record.key.clone();
    let capture = Capture::new(record, Some(generation)).unwrap();
    assert!(cache
        .1
        .state
        .lock()
        .unwrap()
        .retain_capture(capture.clone()));
    // The new-epoch bootstrap runs between promotion entry and Drop, while
    // the request still owns the old, not-yet-bound capture outside the cache.
    let epoch = (generation, cache.era("docs"));
    let manager = state.manager.clone();
    let owner = cache.clone();
    tokio::task::spawn_blocking(move || {
        bootstrap(manager, owner, "docs".into(), key, epoch, false)
    })
    .await
    .unwrap()
    .unwrap();
    assert!(cache.1.state.lock().unwrap().pending.is_empty());
    drop(promotion);
    let reply = capture
        .run(send(&app, "/1/indexes/docs/batch", None, save()))
        .await;
    let absent = state.manager.get_document("docs", "one").unwrap().is_none();
    state.manager.graceful_shutdown().await;
    assert_eq!(
        reply.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "bootstrap removed a live capture before promotion Drop could invalidate it"
    );
    assert!(absent && capture.task().is_none());
}
#[test]
#[serial_test::serial]
fn retry_off_epoch_is_process_wide_at_entry_and_drop() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _mode = mode(false);
    let cache = Arc::new(Cache::default());
    let before = (uuid::Uuid::nil(), cache.era("b"));
    assert!(cache.insert("b", before, [1; 32], "before"));
    let promotion = cache.promotion("a");
    assert!(!cache.insert("b", before, [2; 32], "late-before"));
    let during = (uuid::Uuid::nil(), cache.era("b"));
    assert_eq!(during.1, before.1.wrapping_add(1));
    assert!(cache.insert("b", during, [3; 32], "during"));
    drop(promotion);
    assert!(!cache.insert("b", during, [4; 32], "late-during"));
    assert_eq!(cache.era("b"), during.1.wrapping_add(1));
}
#[test]
#[serial_test::serial]
fn retry_epoch_names_are_bounded_without_evicting_existing_indexes() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _mode = mode(true);
    let cache = Arc::new(Cache::default());
    drop(cache.promotion("first"));
    let first = cache.era("first");
    for n in 0..MAX_ENTRIES {
        drop(cache.promotion(&format!("old-{n}")));
    }
    assert!(
        cache.0.lock().unwrap().eras.len() <= MAX_ENTRIES,
        "promoted index names escape the existing retry admission ceiling"
    );
    assert_eq!(
        cache.era("first"),
        first,
        "capacity evicted a live index epoch"
    );
}
#[test]
#[serial_test::serial]
fn retry_forgetting_a_name_never_revalidates_an_old_epoch() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _mode = mode(true);
    let cache = Cache::default();
    let stale = cache.era("gone");
    cache.forget("gone");
    assert!(cache.0.lock().unwrap().eras.is_empty());
    let current = cache.era("gone");
    assert_ne!(current, stale, "forgetting a name recycled its old epoch");
    assert!(!cache.insert("gone", (uuid::Uuid::nil(), stale), [1; 32], "stale"));
}

#[test]
#[serial_test::serial]
fn retry_off_reset_does_not_touch_durable_state() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _mode = mode(false);
    let cache = Arc::new(Cache::default());
    let poison = cache.clone();
    assert!(std::thread::spawn(move || {
        let _held = poison.1.state.lock().unwrap();
        panic!("test poisons only the unused durable state");
    })
    .join()
    .is_err());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(cache.promotion("a"));
    }));
    assert!(result.is_ok(), "OFF reset touched the durable part");
}
