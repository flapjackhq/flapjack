//! A cold history loader outlives its request, and an index name outlives its index.
//! The barrier is a FIFO in place of the real history file: the loader has already
//! taken the old index's committed position, and cannot write until it is released.
use super::*;
use flapjack::index::manager::publication::{
    publication_admission_is_fenced, publication_epoch_paths_for_target_path, PublicationTarget,
};
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::Write,
    path::Path,
};

const WAIT: Duration = Duration::from_secs(20);
const HISTORY: &str = "ha-retry-results.json";
const BATCH: &str = "/1/indexes/docs/batch";

#[derive(Clone, Copy, PartialEq)]
enum Loader {
    CallerWaits,
    CallerCancelled,
    DamagedHistory,
}

fn add(id: &str) -> Value {
    json!({"requests":[{"action":"addObject","body":{"objectID":id,"count":1}}]})
}
fn open_ends(path: &Path) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target == path)
        .count()
}
/// Any holder of shared publication admission refuses this exclusive attempt.
fn admission_is_held(index: &Path) -> bool {
    let lock = File::open(publication_epoch_paths_for_target_path(index).lock).unwrap();
    match lock.try_lock() {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(error)) => panic!("{error}"),
    }
}
async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}
fn committed(state: &AppState) -> u64 {
    let oplog = state.manager.get_existing_oplog("docs").unwrap().unwrap();
    oplog.committed_seq().unwrap().unwrap_or(0)
}
async fn status(state: &AppState) -> Value {
    let log = state.manager.ha_log().unwrap();
    log.status("docs").await.unwrap()
}
async fn promote(app: &Router) {
    let body = json!({"tenant_id":"docs","promotion_number":1});
    let answer = send(app, "/internal/ha/promote", None, body).await;
    assert_eq!(answer.0, StatusCode::OK, "promotion: {:?}", answer.1);
}
/// Same name, another identity, and only one committed row.
async fn recreate(state: &AppState, app: &Router) {
    let answer = send(
        app,
        "/internal/ha/indexes",
        None,
        json!({"tenant_id":"docs","identity":"cold-docs-again","bucket":"capture-delete",
            "region":"us-east-1","prefix":"cold-retry","snapshots":false}),
    )
    .await;
    assert_eq!(answer.0, StatusCode::ACCEPTED, "register: {:?}", answer.1);
    tokio::time::timeout(WAIT, async {
        while status(state).await["state"] != "following" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the recreated index must become ready");
    promote(app).await;
    let saved = send(app, BATCH, None, add("replacement")).await;
    assert_eq!(saved.0, StatusCode::OK, "new index save: {:?}", saved.1);
}
async fn restart(root: &tempfile::TempDir) -> (Arc<AppState>, Router) {
    let state = TestStateBuilder::at_path(root.path())
        .with_analytics()
        .build_shared();
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.poll_interval = Duration::from_secs(3600);
    config.ack_timeout = Duration::from_secs(10);
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let keys = Arc::new(crate::auth::KeyStore::load_or_create(
        &root.path().join("keys"),
        "cold-test-admin",
    ));
    let app = build_test_router_for_state(state.clone(), root, Some(keys), root.path());
    (state, app)
}

/// Start a cold protected save and stop its real loader at the old history.
async fn hold_loader(
    app: &Router,
    history: &Path,
) -> (File, tokio::task::JoinHandle<(StatusCode, Value)>) {
    assert!(std::process::Command::new("mkfifo")
        .arg(history)
        .status()
        .unwrap()
        .success());
    // O_RDWR owns both ends, so neither side waits to open the FIFO.
    let release = OpenOptions::new()
        .read(true)
        .write(true)
        .open(history)
        .unwrap();
    let request = app.clone();
    let caller = tokio::spawn(async move { send(&request, BATCH, Some("cold"), save()).await });
    until("the real loader must open the old history", || {
        open_ends(history) >= 2
    })
    .await;
    (release, caller)
}
/// A history kept by an OFF run is saved again by its first ON loader.
fn old_history(loader: Loader, through: u64) -> Vec<u8> {
    if loader == Loader::DamagedHistory {
        return b"damaged history".to_vec();
    }
    serde_json::to_vec(&Ledger {
        through,
        off_until: Some(now_ms() + RETENTION_MS),
        operation_marks: true,
        ..Ledger::default()
    })
    .unwrap()
}
/// Retire the index and create its name again around the held loader. A loader
/// that owns the index must be released for the deletion to finish; any other
/// is released only after the replacement. Returns whether the deletion waited.
async fn replace_index(
    state: &AppState,
    app: &Router,
    index: &Path,
    mut release: File,
    bytes: &[u8],
) -> bool {
    let pinned = admission_is_held(index);
    let (manager, log) = (
        state.manager.clone(),
        state.manager.ha_log().unwrap().clone(),
    );
    let mut deletion =
        tokio::spawn(async move { log.retire_index(&manager, "docs", "cold-docs", ()).await });
    let mut waited = false;
    if pinned {
        let target = PublicationTarget::new("docs").unwrap();
        until("the deletion must reach its admission fence", || {
            publication_admission_is_fenced(&state.manager.base_path, &target)
        })
        .await;
        waited = index.exists() && !deletion.is_finished();
        release.write_all(bytes).unwrap();
        // The FIFO ends when its last writer closes.
        release = File::open("/dev/null").unwrap();
    }
    tokio::time::timeout(WAIT, &mut deletion)
        .await
        .expect("the deletion must finish once no loader owns the old index")
        .unwrap()
        .unwrap();
    assert!(!index.exists(), "the old index must be gone");
    recreate(state, app).await;
    if !pinned {
        release.write_all(bytes).unwrap();
    }
    waited
}
/// The loader owns this gate until its last filesystem effect.
async fn loader_finished(state: &AppState) {
    let cache = &state.idempotency_cache.retry_adoption.1;
    let gate = load::gate(&mut cache.loading.lock().unwrap(), "docs").unwrap();
    drop(tokio::time::timeout(WAIT, gate.lock_owned()).await.unwrap());
}
async fn starts_and_saves_after_restart(root: &tempfile::TempDir, leaked: Option<String>) {
    let (state, app) = restart(root).await;
    let after = status(&state).await;
    assert_eq!(
        after["held"],
        Value::Null,
        "the recreated index did not start after an ON restart; old history in its folder: {leaked:?}"
    );
    assert_eq!(leaked, None, "old history reached the recreated index");
    promote(&app).await;
    let saved = send(&app, BATCH, Some("after-restart"), add("after-restart")).await;
    assert_eq!(saved.0, StatusCode::OK, "save after restart: {:?}", saved.1);
    for id in ["replacement", "after-restart"] {
        let found = state.manager.get_document("docs", id).unwrap();
        assert!(found.is_some(), "missing {id}");
    }
    state.manager.graceful_shutdown().await;
}

async fn replaced_while_loading(loader: Loader) {
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture_with_budget(&root, Duration::from_secs(10)).await;
    for id in ["old-1", "old-2", "old-3"] {
        let saved = send(&app, BATCH, None, add(id)).await;
        assert_eq!(saved.0, StatusCode::OK, "old index save: {:?}", saved.1);
    }
    let old = committed(&state);
    let index = root.path().join("docs");
    let history = index.join(HISTORY);
    let (release, caller) = hold_loader(&app, &history).await;
    let caller = if loader == Loader::CallerCancelled {
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        None
    } else {
        Some(caller)
    };
    let bytes = old_history(loader, old);
    let waited = replace_index(&state, &app, &index, release, &bytes).await;
    let new = committed(&state);
    assert!(new < old, "fixture needs a lower position: {new} < {old}");
    loader_finished(&state).await;
    let mut refused = true;
    if let Some(caller) = caller {
        let answer = tokio::time::timeout(WAIT, caller).await.unwrap().unwrap();
        refused = !answer.0.is_success();
    }
    let stale_save = state.manager.get_document("docs", "one").unwrap();
    let leaked = std::fs::read_to_string(&history).ok();
    state.manager.graceful_shutdown().await;
    drop((state, app));

    starts_and_saves_after_restart(&root, leaked).await;
    assert!(
        waited,
        "deletion finished while a loader still used the index"
    );
    assert!(stale_save.is_none(), "old request saved into the new index");
    assert!(refused, "the old request claimed a save it did not make");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_bootstrap_never_writes_old_history_into_a_recreated_index() {
    let _env = ENV_MUTEX.lock().unwrap();
    replaced_while_loading(Loader::CallerWaits).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_bootstrap_cancelled_caller_keeps_the_old_index_owned() {
    let _env = ENV_MUTEX.lock().unwrap();
    replaced_while_loading(Loader::CallerCancelled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_bootstrap_damaged_history_releases_a_waiting_deletion() {
    let _env = ENV_MUTEX.lock().unwrap();
    replaced_while_loading(Loader::DamagedHistory).await;
}

/// The loader may also start only after its index was replaced (busy readers).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retry_bootstrap_of_a_replaced_generation_writes_nothing() {
    let _env = ENV_MUTEX.lock().unwrap();
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _guards = environment(&store.uri());
    let root = tempfile::tempdir().unwrap();
    let (state, app) = fixture_with_budget(&root, Duration::from_secs(10)).await;
    let saved = send(&app, BATCH, None, add("current")).await;
    assert_eq!(saved.0, StatusCode::OK);
    let owner = state.idempotency_cache.retry_adoption.clone();
    let log = state.manager.ha_log().unwrap();
    let current = log.index_context("docs").unwrap().generation();
    let history = root.path().join("docs").join(HISTORY);
    let mut results = Vec::new();
    for generation in [uuid::Uuid::new_v4(), current] {
        let (manager, owner) = (state.manager.clone(), owner.clone());
        let epoch = (generation, owner.era("docs"));
        let loaded = tokio::task::spawn_blocking(move || {
            bootstrap(manager, owner, "docs".into(), "key".into(), epoch, false)
        })
        .await
        .unwrap();
        results.push((loaded.is_ok(), history.exists()));
    }
    state.manager.graceful_shutdown().await;
    assert_eq!(
        results,
        [(false, false), (true, true)],
        "(loaded, history written) for the replaced and then the current generation"
    );
}
