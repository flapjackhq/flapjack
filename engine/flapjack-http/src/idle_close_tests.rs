//! Actual HTTP writes while a real merge is blocked on its first output file.
use axum::{
    routing::{get, post},
    Extension, Router,
};
use flapjack::index::memory::{MemoryBudget, MemoryBudgetConfig};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};
use tantivy::directory::{
    error::{DeleteError, LockError, OpenReadError, OpenWriteError},
    Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle,
    WritePtr,
};

#[derive(Debug, Default)]
struct MergeGate {
    entered: AtomicBool,
    released: Mutex<bool>,
    changed: Condvar,
}
impl MergeGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
}

#[derive(Debug, Clone)]
struct HeldDirectory {
    inner: MmapDirectory,
    gate: Arc<MergeGate>,
}
impl Directory for HeldDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        if std::thread::current()
            .name()
            .is_some_and(|name| name.starts_with("merge_thread_"))
            && !self.gate.entered.swap(true, Ordering::SeqCst)
        {
            let (released, timeout) = self
                .gate
                .changed
                .wait_timeout_while(
                    self.gate.released.lock().unwrap(),
                    Duration::from_secs(400),
                    |released| !*released,
                )
                .unwrap();
            assert!(
                !timeout.timed_out() && *released,
                "fixture must release the merge"
            );
        }
        self.inner.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    manager: Arc<flapjack::IndexManager>,
    budget: Arc<MemoryBudget>,
    gate: Arc<MergeGate>,
    server: tokio::task::JoinHandle<()>,
    client: reqwest::Client,
    base: String,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // Release before any manager/worker destructor can join the real merge.
        self.gate.release();
        self.server.abort();
    }
}
impl Fixture {
    async fn held_merge(budget: Arc<MemoryBudget>) -> Self {
        let root = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
        let manager = state.manager.clone();
        flapjack::index::write_queue::clear_writer_lifecycle_test_events_for_tenant("source");
        manager.create_tenant("source").unwrap();
        let gate = Arc::new(MergeGate::default());
        manager
            .install_directory_for_test_support(
                "source",
                Box::new(HeldDirectory {
                    inner: MmapDirectory::open(root.path().join("source")).unwrap(),
                    gate: gate.clone(),
                }),
                budget.clone(),
            )
            .unwrap();
        // Use the production handlers and real TCP; no mock completion or task status.
        let app = Router::new()
            .route(
                "/1/indexes/:index",
                post(crate::handlers::objects::add_documents),
            )
            .route(
                "/1/indexes/:index/task/:task",
                get(crate::handlers::tasks::get_task_for_index),
            )
            .route(
                "/1/indexes/:index/:object",
                get(crate::handlers::objects::get_object),
            )
            .layer(Extension(crate::auth::AuthenticatedAppId(
                "idle-close-fixture".into(),
            )))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fixture = Self {
            _root: root,
            manager,
            budget,
            gate,
            server,
            client: reqwest::Client::new(),
            base,
        };
        for n in 0..8 {
            let response = fixture.save(&format!("seed-{n}")).await;
            fixture
                .publish_and_read(response, &format!("seed-{n}"))
                .await;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while !fixture.gate.entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("eight committed segments must start the actual merge");
        fixture
    }
    async fn save(&self, id: &str) -> reqwest::Response {
        self.client
            .post(format!("{}/1/indexes/source", self.base))
            .json(&serde_json::json!({"objectID":id,"title":"retained"}))
            .send()
            .await
            .unwrap()
    }
    async fn publish_and_read(&self, response: reqwest::Response, id: &str) {
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(
            status.is_success(),
            "HTTP {status} for {id}: {body}; pause={:?}",
            std::fs::read_to_string(
                self._root
                    .path()
                    .join("source/write_backpressure_pause.json")
            )
        );
        let task = body["taskID"].as_i64().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let r = self
                    .client
                    .get(format!("{}/1/indexes/source/task/{task}", self.base))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
                let task: serde_json::Value = r.json().await.unwrap();
                if task["status"] == "published" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let r = self
            .client
            .get(format!("{}/1/indexes/source/{id}", self.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let record: serde_json::Value = r.json().await.unwrap();
        assert_eq!(record["objectID"], id);
        assert_eq!(record["title"], "retained");
    }
    async fn budget_released(&self) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while self.budget.active_writers() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("writer budget must be returned after merges finish");
    }
}
fn isolated_budget() -> Arc<MemoryBudget> {
    Arc::new(MemoryBudget::new(MemoryBudgetConfig::default()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contended_writer_yield_measures_the_unchanged_customer_wait() {
    let _env =
        crate::test_helpers::with_env_var("FLAPJACK_WRITE_QUEUE_WRITER_IDLE_TIMEOUT_MS", "60000");
    let budget = Arc::new(MemoryBudget::new(MemoryBudgetConfig {
        max_concurrent_writers: 1,
        ..Default::default()
    }));
    let fixture = Fixture::held_merge(budget.clone()).await;
    fixture.manager.create_tenant("contender").unwrap();
    fixture
        .manager
        .install_directory_for_test_support(
            "contender",
            Box::new(MmapDirectory::open(fixture._root.path().join("contender")).unwrap()),
            budget,
        )
        .unwrap();
    let competing = || {
        vec![flapjack::types::Document {
            id: "competing".into(),
            fields: Default::default(),
        }]
    };
    let other = fixture.manager.clone();
    let held = fixture.gate.clone();
    // The contender is refused, not queued, since the client wait became 1.5 s.
    let contender = tokio::spawn(async move {
        let task = other.add_documents("contender", competing()).unwrap();
        let error = other.wait_for_write_durable(&task.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                flapjack::error::FlapjackError::TooManyConcurrentWrites { .. }
            ),
            "{error:?}"
        );
        assert_eq!(error.retry_after(), Some(Duration::from_secs(1)));
        assert!(
            !*held.released.lock().unwrap(),
            "the refusal must come while the holder's merge is held"
        );
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !fixture
            .manager
            .writer_waiter_present_for_test_support("source")
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the second real index must register a budget waiter");
    // The worker checks waiters every100ms and joins the held merge when yielding.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let gate = fixture.gate.clone();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        gate.release();
    });
    let started = std::time::Instant::now();
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        fixture.save("behind-contended-yield"),
    )
    .await
    .unwrap();
    let seconds = started.elapsed().as_secs_f64();
    println!("CONTENDED WRITER YIELD headers_seconds={seconds:.6} held_merge_seconds=3.0 calls=1");
    assert!(
        seconds >= 3.0,
        "this measurement must include the unchanged merge join"
    );
    fixture
        .publish_and_read(response, "behind-contended-yield")
        .await;
    contender.await.unwrap();
    release.await.unwrap();
    assert!(
        flapjack::index::write_queue::writer_lifecycle_test_events("source")
            .iter()
            .any(|event| event.reason == "waiter_yield" && event.phase == "merge_quiesced")
    );
    assert!(fixture
        .manager
        .get_document("contender", "competing")
        .unwrap()
        .is_none());
    let resent = fixture
        .manager
        .add_documents("contender", competing())
        .unwrap();
    fixture
        .manager
        .wait_for_write_durable(&resent.id)
        .await
        .unwrap();
    assert_eq!(
        fixture.manager.get_task(&resent.id).unwrap().status,
        flapjack::types::TaskStatus::Succeeded
    );
    assert!(fixture
        .manager
        .get_document("contender", "competing")
        .unwrap()
        .is_some());
    fixture.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_close_during_held_merge_keeps_http_writes_under_one_second() {
    let _env =
        crate::test_helpers::with_env_var("FLAPJACK_WRITE_QUEUE_WRITER_IDLE_TIMEOUT_MS", "500");
    let fixture = Fixture::held_merge(isolated_budget()).await;
    tokio::time::sleep(Duration::from_millis(750)).await;
    let response = tokio::time::timeout(Duration::from_secs(1), fixture.save("after-idle")).await;
    if response.is_err() {
        fixture.gate.release();
        fixture.manager.graceful_shutdown().await;
    }
    let response =
        response.expect("write response headers must arrive within1s while the merge remains held");
    fixture.publish_and_read(response, "after-idle").await;
    assert!(
        !*fixture.gate.released.lock().unwrap(),
        "publication must not require releasing the merge"
    );
    fixture.gate.release();
    fixture.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_close_after_held_merge_finishes_returns_writer_budget_on_next_tick() {
    let _env =
        crate::test_helpers::with_env_var("FLAPJACK_WRITE_QUEUE_WRITER_IDLE_TIMEOUT_MS", "2000");
    let fixture = Fixture::held_merge(isolated_budget()).await;
    tokio::time::sleep(Duration::from_millis(2250)).await;
    assert_eq!(fixture.budget.active_writers(), 1);
    fixture.gate.release();
    tokio::time::timeout(Duration::from_secs(1), fixture.budget_released())
        .await
        .expect("the next idle tick must close without starting a fresh two-second idle period");
    assert!(
        flapjack::index::write_queue::writer_lifecycle_test_events("source")
            .iter()
            .any(|e| e.reason == "idle_timeout" && e.phase == "merge_quiesced")
    );
    // Publication is still present after the idle close releases memory.
    assert!(fixture
        .manager
        .get_document("source", "seed-7")
        .unwrap()
        .is_some());
    fixture.manager.graceful_shutdown().await;
}

async fn assert_explicit_close_after_idle_deferral(action: &'static str) {
    let _env =
        crate::test_helpers::with_env_var("FLAPJACK_WRITE_QUEUE_WRITER_IDLE_TIMEOUT_MS", "500");
    let fixture = Fixture::held_merge(isolated_budget()).await;
    // Prove this particular writer has reached the deferred-close state.
    tokio::time::timeout(Duration::from_secs(3), async {
        while !flapjack::index::write_queue::writer_lifecycle_test_events("source")
            .iter()
            .any(|e| e.reason == "idle_timeout" && e.phase == "deferred")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("idle close must have deferred for this held merge");
    let manager = fixture.manager.clone();
    let mut operation = tokio::spawn(async move {
        match action {
            "shutdown" => manager.graceful_shutdown().await,
            "unload" => manager.unload(&"source".into()).unwrap(),
            "delete" => manager.delete_tenant(&"source".into()).await.unwrap(),
            "move" => {
                let task = manager.move_index("source", "destination").await.unwrap();
                assert_eq!(task.status, flapjack::types::TaskStatus::Succeeded);
            }
            _ => unreachable!(),
        }
    });
    // Wait for the actual explicit close, rather than an arbitrary sleep.
    tokio::time::timeout(Duration::from_secs(3), async {
        while !flapjack::index::write_queue::writer_lifecycle_test_events("source")
            .iter()
            .any(|e| e.reason != "idle_timeout" && e.phase == "close_started")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("explicit lifecycle close must join the deferred writer's merge");
    if action == "unload" {
        // unload already returns before its channel-close worker finishes.
        (&mut operation).await.unwrap();
    } else {
        assert!(
            !operation.is_finished(),
            "{action} completed before merge release"
        );
    }
    assert!(
        !flapjack::index::write_queue::writer_lifecycle_test_events("source")
            .iter()
            .any(|e| e.phase == "merge_quiesced")
    );
    assert_eq!(
        fixture.budget.active_writers(),
        1,
        "{action} must retain merge ownership"
    );
    assert!(fixture._root.path().join("source").exists());
    assert!(!fixture._root.path().join("destination").exists());
    fixture.gate.release();
    if action != "unload" {
        operation.await.unwrap();
    }
    fixture.budget_released().await;
    if action == "move" {
        assert!(fixture
            .manager
            .get_document("destination", "seed-7")
            .unwrap()
            .is_some());
    }
    fixture.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_close_deferral_preserves_shutdown_merge_join() {
    assert_explicit_close_after_idle_deferral("shutdown").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_close_deferral_preserves_unload_merge_join() {
    assert_explicit_close_after_idle_deferral("unload").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_close_deferral_preserves_delete_merge_join() {
    assert_explicit_close_after_idle_deferral("delete").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_close_deferral_preserves_move_merge_join() {
    assert_explicit_close_after_idle_deferral("move").await;
}

// Same real eight-input merge, held across the production30s sampler cadence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_merge_with_one_http_write_per_forty_seconds_has_no_refusals() {
    let _env =
        crate::test_helpers::with_env_var("FLAPJACK_WRITE_QUEUE_WRITER_IDLE_TIMEOUT_MS", "500");
    let fixture = Fixture::held_merge(isolated_budget()).await;
    fixture
        .manager
        .reset_backpressure_sampler_for_test_support("source");
    let start = tokio::time::Instant::now();
    for n in 0..8 {
        tokio::time::sleep_until(start + Duration::from_secs(n * 40)).await;
        let id = format!("slow-merge-{n}");
        let sent = std::time::Instant::now();
        println!("SLOW_MERGE_REQUEST n={n} elapsed={:?}", start.elapsed());
        let request = fixture.save(&id);
        tokio::pin!(request);
        let (response, on_time) =
            match tokio::time::timeout(Duration::from_secs(1), &mut request).await {
                Ok(response) => (response, true),
                Err(_) => {
                    println!(
                        "SLOW_MERGE_LATE n={n} pause={:?} lifecycle={:?}",
                        std::fs::read_to_string(
                            fixture
                                ._root
                                .path()
                                .join("source/write_backpressure_pause.json")
                        ),
                        flapjack::index::write_queue::writer_lifecycle_test_events("source")
                            .iter()
                            .rev()
                            .take(3)
                            .collect::<Vec<_>>()
                    );
                    // Observe the same request's effect; never retry the write.
                    (
                        tokio::time::timeout(Duration::from_secs(5), &mut request)
                            .await
                            .expect("late request must become observable for diagnosis"),
                        false,
                    )
                }
            };
        println!(
            "SLOW_MERGE_HEADERS n={n} elapsed={:?} status={}",
            sent.elapsed(),
            response.status()
        );
        fixture.publish_and_read(response, &id).await;
        assert!(
            on_time,
            "an active merge must not block HTTP writes: request{n} exceeded1s"
        );
        assert!(!*fixture.gate.released.lock().unwrap());
    }
    fixture.gate.release();
    fixture.manager.graceful_shutdown().await;
}
