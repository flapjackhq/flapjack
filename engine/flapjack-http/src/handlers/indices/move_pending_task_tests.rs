//! An ordinary move answers with a pending task and finishes in the
//! background (durable, replayed at startup, keyed by an optional requestId).
use super::*;
use crate::test_helpers::TestStateBuilder;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::{delete, get, post},
    Router,
};
use flapjack::analytics::AnalyticsConfig;
use flapjack::index::manager::publication::{
    PreStagedPublication, PublicationFaultPoint, PublicationRepairStatus, PublicationTarget,
    PublicationTargetDisposition,
};
use flapjack::index::manager::{MoveTestAction, MoveTestPause, MoveTestStep};
use flapjack::query_suggestions::QsConfigStore;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use std::time::Instant;
use tempfile::TempDir;
use tokio::time::{timeout, Duration};
use tower::ServiceExt;

fn router(state: Arc<AppState>) -> Router {
    crate::router::app_id_layer(
        Router::new()
            .route(
                "/1/indexes/:indexName/operation",
                post(operation_index).get(read_move_request),
            )
            .route("/1/task/:task_id", get(crate::handlers::tasks::get_task))
            .route(
                "/1/indexes/:indexName/task/:task_id",
                get(crate::handlers::tasks::get_task_for_index),
            )
            .route(
                "/1/indexes/:indexName/settings",
                post(crate::handlers::settings::set_settings),
            )
            .route(
                "/1/indexes/:indexName/batch",
                post(crate::handlers::objects::add_documents),
            )
            .route(
                "/1/indexes/:indexName/query",
                post(crate::handlers::search::search),
            )
            .route("/1/indexes/:indexName", delete(delete_index))
            .with_state(state),
    )
}

async fn send(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned())),
    )
}

async fn post_move(app: &Router, body: Value) -> (StatusCode, Value, Duration) {
    let started = Instant::now();
    let (status, body) = send(app, "POST", "/1/indexes/source/operation", Some(body)).await;
    (status, body, started.elapsed())
}

async fn read_task(app: &Router, index: &str, task: &Value) -> (StatusCode, Value) {
    send(app, "GET", &format!("/1/indexes/{index}/task/{task}"), None).await
}

/// Poll like the stock client's waitForTask: stop on anything but notPublished.
async fn wait_task(app: &Router, index: &str, task: &Value) -> (StatusCode, Value) {
    timeout(Duration::from_secs(60), async {
        loop {
            let (status, body) = read_task(app, index, task).await;
            if !(status == StatusCode::OK && body["status"] == "notPublished") {
                return (status, body);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("task never left notPublished")
}

async fn populated(state: &Arc<AppState>, name: &str, ids: &[&str]) {
    state.manager.create_tenant(name).unwrap();
    if !ids.is_empty() {
        state
            .manager
            .add_documents_sync(
                name,
                ids.iter()
                    .map(|id| {
                        flapjack::Document::from_json(&json!({"objectID":id,"name":"Item"}))
                            .unwrap()
                    })
                    .collect(),
            )
            .await
            .unwrap();
    }
    drop(
        state
            .manager
            .quiesce_tenant(&name.to_owned())
            .await
            .unwrap(),
    );
}

fn ids(state: &AppState, name: &str) -> Vec<String> {
    let mut ids = state
        .manager
        .search(name, "Item", None, None, 100)
        .unwrap()
        .documents
        .into_iter()
        .map(|hit| hit.document.id)
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

fn tree_bytes(root: &FsPath) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &FsPath, directory: &FsPath, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    std::fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

fn write_sidecars(base: &FsPath, index: &str, marker: &str) {
    let qs = QsConfigStore::new(base)
        .target_artifact_paths(index)
        .unwrap();
    std::fs::create_dir_all(&qs.root_dir).unwrap();
    std::fs::write(&qs.config_path, format!("{marker}-config")).unwrap();
    std::fs::write(&qs.status_path, format!("{marker}-status")).unwrap();
    let analytics = AnalyticsConfig::for_data_dir(base).target_artifact_paths(index);
    std::fs::create_dir_all(&analytics.searches_dir).unwrap();
    std::fs::write(
        analytics.searches_dir.join("search.parquet"),
        format!("{marker}-search"),
    )
    .unwrap();
}

fn sidecars(base: &FsPath, index: &str) -> Vec<Option<Vec<u8>>> {
    let qs = QsConfigStore::new(base)
        .target_artifact_paths(index)
        .unwrap();
    let analytics = AnalyticsConfig::for_data_dir(base).target_artifact_paths(index);
    [
        qs.config_path,
        qs.status_path,
        analytics.searches_dir.join("search.parquet"),
    ]
    .iter()
    .map(|path| std::fs::read(path).ok())
    .collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A. The answer arrives while the job is held after staging; the task reads
/// notPublished until the destination is whole and the source is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_move_answers_before_the_work_and_publishes_only_when_complete() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["new1", "new2"]).await;
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    let pause = Arc::new(MoveTestPause::default());
    state
        .manager
        .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));

    let (status, body, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = body["taskID"].clone();
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();

    let (status, pending) = read_task(&app, "source", &task).await;
    assert_eq!(
        (status, pending["status"].clone()),
        (StatusCode::OK, json!("notPublished"))
    );
    assert_eq!(
        ids(&state, "destination"),
        ["old"],
        "old destination is served until activation"
    );
    assert!(tmp.path().join("source").exists());

    pause.resume();
    let (status, done) = wait_task(&app, "source", &task).await;
    assert_eq!(
        (status, done["status"].clone()),
        (StatusCode::OK, json!("published")),
        "{done}"
    );
    assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
    assert!(!tmp.path().join("source").exists());
    state.manager.drain_all_write_queues().await.unwrap();
}

/// C. The destination keeps its own analytics and query-suggestion sidecars;
/// the source's are removed with the source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_move_keeps_destination_sidecars_and_removes_source_sidecars() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    write_sidecars(tmp.path(), "source", "source");
    write_sidecars(tmp.path(), "destination", "destination");
    let destination_before = sidecars(tmp.path(), "destination");
    assert!(destination_before.iter().all(Option::is_some));
    let app = router(state.clone());

    let (status, body, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, done) = wait_task(&app, "source", &body["taskID"]).await;
    assert_eq!(
        (status, done["status"].clone()),
        (StatusCode::OK, json!("published")),
        "{done}"
    );

    assert_eq!(ids(&state, "destination"), ["new"]);
    assert_eq!(sidecars(tmp.path(), "destination"), destination_before);
    assert!(sidecars(tmp.path(), "source").iter().all(Option::is_none));
    state.manager.drain_all_write_queues().await.unwrap();
}

/// Test path of [`move_kill_child`], run as a separate process.
const KILL_CHILD: &str = "handlers::indices::move_pending_task_tests::move_kill_child";

fn step_name(step: MoveTestStep) -> String {
    format!("{step:?}")
}

fn step_from_name(name: &str) -> MoveTestStep {
    use PublicationFaultPoint as P;
    [
        MoveTestStep::BeforeFences,
        MoveTestStep::Publication(P::BeforeStagingDigest),
        MoveTestStep::Publication(P::AfterPrepareJournal),
        MoveTestStep::Publication(P::AfterStagingPromote),
        MoveTestStep::Publication(P::BeforeCommitJournal),
        MoveTestStep::BeforeCommitMark,
        MoveTestStep::BeforeSourceRemoval,
        MoveTestStep::BeforeTaskRecord,
        MoveTestStep::AfterFences,
    ]
    .into_iter()
    .find(|step| step_name(*step) == name)
    .unwrap()
}

/// Child process body: start a move whose job panics at the named step. The
/// pending-move monitor must abort the process; returning is a failure.
#[test]
#[ignore = "run only as a child process by the kill-point tests"]
fn move_kill_child() {
    let (Ok(dir), Ok(step)) = (
        std::env::var("FLAPJACK_MOVE_KILL_DIR"),
        std::env::var("FLAPJACK_MOVE_KILL_STEP"),
    ) else {
        return;
    };
    let action = match std::env::var("FLAPJACK_MOVE_KILL_ACTION").as_deref() {
        // Replace the task's record file with a directory, holding the record
        // aside: writing the final status then fails.
        Ok("record_fails") => {
            let dir = PathBuf::from(&dir);
            MoveTestAction::Run(Arc::new(move || {
                let held = dir.join("held-record");
                std::fs::create_dir_all(&held).unwrap();
                for entry in std::fs::read_dir(dir.join(".settings_tasks")).unwrap() {
                    let path = entry.unwrap().path();
                    if path
                        .extension()
                        .is_some_and(|extension| extension == "json")
                    {
                        std::fs::rename(&path, held.join(path.file_name().unwrap())).unwrap();
                        std::fs::create_dir(&path).unwrap();
                    }
                }
            }))
        }
        _ => MoveTestAction::Panic,
    };
    let runtime = runtime();
    runtime.block_on(async {
        let state = TestStateBuilder::at_path(FsPath::new(&dir)).build_shared();
        state
            .manager
            .set_move_test_hook(step_from_name(&step), action);
        let app = router(state.clone());
        // As the API sends it: a crash after the source removal must not then
        // read as a missing source.
        let body = json!({"operation":"move","destination":"destination","requireSource":true,"requestId":"kill:1"});
        let _ = timeout(Duration::from_secs(20), post_move(&app, body)).await;
        tokio::time::sleep(Duration::from_secs(20)).await;
    });
    panic!("the process was not aborted at {step}");
}

/// Run [`move_kill_child`] on `dir` and require that it ended by abort.
fn run_kill_child(dir: &FsPath, step: MoveTestStep) {
    let stderr = run_kill_child_with(dir, step, "panic");
    assert!(stderr.contains("simulated"), "{step:?}: {stderr}");
}

fn run_kill_child_with(dir: &FsPath, step: MoveTestStep, action: &str) -> String {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            KILL_CHILD,
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("FLAPJACK_MOVE_KILL_DIR", dir)
        .env("FLAPJACK_MOVE_KILL_STEP", step_name(step))
        .env("FLAPJACK_MOVE_KILL_ACTION", action)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            output.status.signal(),
            Some(6),
            "{step:?}: the child must end by abort, got {:?}: {stderr}",
            output.status
        );
    }
    stderr
}

/// The single move record's task id, read from the data folder.
fn recorded_task(dir: &FsPath) -> Value {
    recorded_task_in(&dir.join(".settings_tasks"))
}

fn recorded_task_in(records: &FsPath) -> Value {
    let mut records = std::fs::read_dir(records)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 1, "{records:?}");
    let record: Value = serde_json::from_slice(&std::fs::read(records.remove(0)).unwrap()).unwrap();
    record["task"]["numeric_id"].clone()
}

fn prepare_kill_fixture(tmp: &TempDir) -> Vec<Option<Vec<u8>>> {
    let setup = runtime();
    let destination_sidecars = setup.block_on(async {
        let state = TestStateBuilder::new(tmp).build_shared();
        populated(&state, "source", &["new1", "new2"]).await;
        populated(&state, "destination", &["old"]).await;
        write_sidecars(tmp.path(), "source", "source");
        write_sidecars(tmp.path(), "destination", "destination");
        state.manager.drain_all_write_queues().await.unwrap();
        sidecars(tmp.path(), "destination")
    });
    setup.shutdown_timeout(Duration::from_secs(1));
    destination_sidecars
}

/// B and E5. The job panics at every named stage; the process aborts. After
/// startup the destination is whole (never quarantined, never a mix), the
/// source is gone, and the same task id reads published, under its requestId too.
#[test]
fn pending_move_panic_at_each_stage_aborts_and_startup_replay_finishes_the_move() {
    use PublicationFaultPoint as P;
    for step in [
        MoveTestStep::BeforeFences,
        MoveTestStep::Publication(P::BeforeStagingDigest),
        MoveTestStep::Publication(P::AfterPrepareJournal),
        MoveTestStep::Publication(P::AfterStagingPromote),
        MoveTestStep::Publication(P::BeforeCommitJournal),
        // After the commit journal, before the mark: replay uses that journal.
        MoveTestStep::BeforeCommitMark,
        MoveTestStep::BeforeSourceRemoval,
        MoveTestStep::BeforeTaskRecord,
    ] {
        let tmp = TempDir::new().unwrap();
        let destination_sidecars = prepare_kill_fixture(&tmp);
        run_kill_child(tmp.path(), step);
        let task = recorded_task(tmp.path());

        let restarted = runtime();
        restarted.block_on(async {
            let state = TestStateBuilder::new(&tmp).build_shared();
            state.manager.set_deleted_index_hold(HOLD);
            let reports = crate::server::run_pre_serve_barrier(&state).await.unwrap();
            // A committed move whose destination was written after commit (its
            // own replication row) reports Clean/Unavailable: digest evidence
            // no longer matches. That is not quarantine.
            assert!(
                reports
                    .iter()
                    .all(|report| report.status != PublicationRepairStatus::Quarantined),
                "{step:?}: {reports:?}"
            );
            let app = router(state.clone());
            let (status, done) = read_task(&app, "source", &task).await;
            assert_eq!(
                (status, done["status"].clone()),
                (StatusCode::OK, json!("published")),
                "{step:?}: {done}"
            );
            assert_eq!(ids(&state, "destination"), ["new1", "new2"], "{step:?}");
            assert!(!tmp.path().join("source").exists(), "{step:?}");
            assert_eq!(sidecars(tmp.path(), "destination"), destination_sidecars, "{step:?}");
            assert!(sidecars(tmp.path(), "source").iter().all(Option::is_none), "{step:?}");
            assert!(
                tree_bytes(&tmp.path().join(".publication_quarantine")).is_empty(),
                "{step:?}: nothing may be quarantined"
            );
            // E9: a replayed source removal records the hold again. Killed
            // after the removal, the hold died with the process (memory only).
            if step != MoveTestStep::BeforeTaskRecord {
                let (status, refused) = batch_to(&app, "source").await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{step:?}: {refused}");
                assert!(!tmp.path().join("source").exists(), "{step:?}");
            }
            let (_, repeat, _) = post_move(
                &app,
                json!({"operation":"move","destination":"destination","requireSource":true,"requestId":"kill:1"}),
            )
            .await;
            assert_eq!(repeat["taskID"], task, "{step:?}: the requestId survives the restart");
            let (status, _) = send(
                &app,
                "POST",
                "/1/indexes/destination/batch",
                Some(json!({"requests":[{"action":"addObject","body":{"objectID":"after","name":"Item"}}]})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{step:?}: writable after recovery");
            state.manager.drain_all_write_queues().await.unwrap();
        });
        restarted.shutdown_timeout(Duration::from_secs(1));
    }
}

/// E5. Replay of a killed move that can no longer stage fails the task (400)
/// and leaves both indexes as they were.
#[cfg(unix)]
#[test]
fn replay_of_a_killed_move_that_cannot_stage_fails_the_task() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child(tmp.path(), MoveTestStep::BeforeFences);
    let task = recorded_task(tmp.path());
    let unreadable = tmp.path().join("source").join("settings.json");
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    let restarted = runtime();
    restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
        let app = router(state.clone());
        let (status, failed) = read_task(&app, "source", &task).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
        assert_eq!(failed["message"], "The move failed.");
        assert_eq!(failed["code"], "move_failed");
        assert!(
            matches!(state.manager.get_task(&task.to_string()).unwrap().status,
            flapjack::TaskStatus::Failed(message) if message.starts_with(MOVE_FAILED_PREFIX))
        );
        assert_eq!(ids(&state, "destination"), ["old"]);
        assert_eq!(ids(&state, "source"), ["new1", "new2"]);
        state.manager.drain_all_write_queues().await.unwrap();
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
}

#[cfg(unix)]
fn move_publication_journals(base: &FsPath) -> Vec<(PathBuf, Value)> {
    std::fs::read_dir(base.join(".publication/destination"))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path().join("journal.json");
            path.is_file().then(|| {
                let journal = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                (path, journal)
            })
        })
        .collect()
}

/// A self-referential link fails to read even as root; mode000 does not.
#[cfg(unix)]
fn block_move_source_settings(base: &FsPath) -> Vec<u8> {
    let path = base.join("source/settings.json");
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("settings.json", &path).unwrap();
    std::fs::read(&path).expect_err("source settings must be unreadable for the effective user");
    saved
}
#[cfg(unix)]
fn restore_move_source_settings(base: &FsPath, saved: &[u8]) {
    let path = base.join("source/settings.json");
    if std::fs::symlink_metadata(&path).is_ok() {
        std::fs::remove_file(&path).unwrap();
        std::fs::write(path, saved).unwrap();
    }
}

/// Activation committed before the intent mark: restart must finish that
/// publication instead of copying the unreadable source again.
#[cfg(unix)]
#[test]
fn move_promise_committed_replay_does_not_recopy_an_unreadable_source() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child(tmp.path(), MoveTestStep::BeforeCommitMark);
    let task = recorded_task(tmp.path());
    let saved: Value = serde_json::from_slice(
        &std::fs::read(
            tmp.path()
                .join(".settings_tasks")
                .join(format!("{task}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_ne!(saved["intent"]["committed"], json!(true));
    let journals = move_publication_journals(tmp.path());
    assert_eq!(journals.len(), 1);
    assert_eq!(journals[0].1["phase"], "committed");
    let saved_settings = block_move_source_settings(tmp.path());
    let restarted = runtime();
    restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        let replay = crate::server::run_pre_serve_barrier(&state).await;
        restore_move_source_settings(tmp.path(), &saved_settings);
        replay.unwrap();
        let app = router(state.clone());
        let (status, answer) = read_task(&app, "source", &task).await;
        assert_eq!(
            (status, answer["status"].clone()),
            (StatusCode::OK, json!("published")),
            "{answer}"
        );
        assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
        assert!(!tmp.path().join("source").exists());
        state.manager.drain_all_write_queues().await.unwrap();
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
}

/// Missing commit evidence must not turn a committed replacement into an
/// unchanged promise during startup's unjournaled-staging cleanup.
#[cfg(unix)]
#[test]
fn move_promise_missing_journal_on_restart_has_no_unchanged_guarantee() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child(tmp.path(), MoveTestStep::BeforeCommitMark);
    let task = recorded_task(tmp.path());
    let journals = move_publication_journals(tmp.path());
    assert_eq!(journals.len(), 1);
    assert_eq!(journals[0].1["phase"], "committed");
    assert!(!journals[0].0.parent().unwrap().join("staging").exists());
    std::fs::remove_file(&journals[0].0).unwrap();
    let saved_settings = block_move_source_settings(tmp.path());
    let restarted = runtime();
    restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        let replay = crate::server::run_pre_serve_barrier(&state).await;
        restore_move_source_settings(tmp.path(), &saved_settings);
        replay.unwrap();
        let app = router(state.clone());
        let answer = read_task(&app, "source", &task).await;
        assert_eq!(
            answer,
            (
                StatusCode::BAD_REQUEST,
                json!({"message":"The task failed.","status":400,"code":"task_failed"})
            )
        );
        assert_eq!(ids(&state, "source"), ["new1", "new2"]);
        assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
        state.manager.drain_all_write_queues().await.unwrap();
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
}

/// Failure after promotion plus a failed rollback cannot promise unchanged data.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_promise_failed_rollback_never_claims_both_indexes_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    struct RestorePermissions(Arc<std::sync::Mutex<Vec<(PathBuf, std::fs::Permissions)>>>);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            for (path, permissions) in self.0.lock().unwrap().drain(..) {
                std::fs::set_permissions(path, permissions).unwrap();
            }
        }
    }
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let destination_before = tree_bytes(&tmp.path().join("destination"));
    let modes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let restore = RestorePermissions(modes.clone());
    let base = tmp.path().to_owned();
    state.manager.set_move_test_hook(
        MoveTestStep::Publication(PublicationFaultPoint::BeforeCommitJournal),
        MoveTestAction::Run(Arc::new(move || {
            // The live tree has been promoted. Prevent both committing its
            // journal and renaming the backup back into the live namespace.
            let mut directories = vec![base.clone()];
            for target in std::fs::read_dir(base.join(".publication")).unwrap() {
                for transaction in std::fs::read_dir(target.unwrap().path()).unwrap() {
                    let path = transaction.unwrap().path();
                    if path.is_dir() {
                        directories.push(path);
                    }
                }
            }
            for directory in directories {
                let permissions = std::fs::metadata(&directory).unwrap().permissions();
                modes.lock().unwrap().push((directory.clone(), permissions));
                std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555))
                    .unwrap();
            }
        })),
    );
    let (_, body, _) = post_move(&app, move_body(Some("rollback-fails"))).await;
    let (status, answer) = wait_task(&app, "source", &body["taskID"]).await;
    drop(restore);
    let journals = move_publication_journals(tmp.path());
    assert_eq!(journals.len(), 1);
    assert_eq!(journals[0].1["phase"], "prepared");
    assert!(journals[0].0.parent().unwrap().join("backup").is_dir());
    assert_ne!(
        tree_bytes(&tmp.path().join("destination")),
        destination_before,
        "the injected rollback failure must leave a changed destination"
    );
    assert_eq!(
        (status, answer),
        (
            StatusCode::BAD_REQUEST,
            json!({"message":"The task failed.","status":400,"code":"task_failed"})
        )
    );
    let receipt = send(
        &app,
        "GET",
        "/1/indexes/source/operation?requestId=rollback-fails",
        None,
    )
    .await;
    assert_eq!(
        receipt,
        (
            StatusCode::BAD_REQUEST,
            json!({"message":"The task failed.","status":400,"code":"task_failed"})
        )
    );
    assert_eq!(ids(&state, "source"), ["new"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// B (copy). What an unscoped copy killed during its staging copy or digest
/// leaves on disk: a transaction namespace with a full staging tree and no
/// journal. The destination was never deleted, cleared or moved (epoch 0).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "red on purpose: shows copy's pre-journal restart quarantining an epoch-0 destination; not repaired in this spike"]
async fn copy_killed_before_journal_into_epoch_zero_destination_keeps_it_served() {
    let tmp = TempDir::new().unwrap();
    {
        let state = TestStateBuilder::new(&tmp).build_shared();
        populated(&state, "source", &["new"]).await;
        populated(&state, "destination", &["old"]).await;
        let publication = PreStagedPublication::prepare(
            tmp.path(),
            PublicationTarget::new("destination").unwrap(),
        )
        .unwrap();
        copy_tree(&tmp.path().join("source"), &publication.paths().staging);
        state.manager.drain_all_write_queues().await.unwrap();
    }
    let state = TestStateBuilder::new(&tmp).build_shared();
    let reports = crate::server::run_pre_serve_barrier(&state).await.unwrap();
    let app = router(state.clone());
    let (status, search) = send(
        &app,
        "POST",
        "/1/indexes/destination/query",
        Some(json!({"query":"Item"})),
    )
    .await;
    let quarantined = tree_bytes(&tmp.path().join(".publication_quarantine")).len();
    let write = send(
        &app,
        "POST",
        "/1/indexes/destination/batch",
        Some(
            json!({"requests":[{"action":"addObject","body":{"objectID":"later","name":"Item"}}]}),
        ),
    )
    .await;
    let copy_again = send(
        &app,
        "POST",
        "/1/indexes/source/operation",
        Some(json!({"operation":"copy","destination":"destination","requireSource":true})),
    )
    .await;
    eprintln!(
        "B copy quarantine: reports {reports:?}; quarantined files {quarantined}; search {status} nbHits {}; write after {write:?}; copy again {copy_again:?}; destination ids now {:?}",
        search["nbHits"],
        ids(&state, "destination")
    );
    assert!(
        reports
            .iter()
            .all(|report| report.disposition != PublicationTargetDisposition::Unavailable)
            && quarantined == 0,
        "healthy destination reported {reports:?}; {quarantined} quarantined files; search answered {status} {search}"
    );
    assert_eq!(
        (status, search["nbHits"].clone()),
        (StatusCode::OK, json!(1))
    );
    state.manager.drain_all_write_queues().await.unwrap();
}

fn copy_tree(from: &FsPath, to: &FsPath) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// D. Writes, settings and task reads while the job holds its fences. No write
/// acknowledged after the move's answer may be lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_settings_and_task_reads_during_pending_move_get_defined_answers() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    let pause = Arc::new(MoveTestPause::default());
    state
        .manager
        .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
    let (status, body, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = body["taskID"].clone();
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();

    let write = |index: &'static str, id: &'static str| {
        let app = app.clone();
        async move {
            send(
                &app,
                "POST",
                &format!("/1/indexes/{index}/batch"),
                Some(json!({"requests":[{"action":"addObject","body":{"objectID":id,"name":"Item"}}]})),
            )
            .await
        }
    };
    let destination_write = timeout(
        Duration::from_secs(5),
        write("destination", "late_destination"),
    )
    .await
    .expect("destination write must answer while the move runs");
    let source_write = timeout(Duration::from_secs(5), write("source", "late_source"))
        .await
        .expect("source write must answer while the move runs");
    let settings = timeout(
        Duration::from_secs(5),
        send(
            &app,
            "POST",
            "/1/indexes/destination/settings",
            Some(json!({"hitsPerPage":7})),
        ),
    )
    .await
    .expect("settings write must answer while the move runs");
    let (task_status, task_body) = read_task(&app, "source", &task).await;
    eprintln!(
        "D during move: destination write {destination_write:?}; source write {source_write:?}; settings {settings:?}; task {task_status} {task_body}"
    );
    assert_eq!(task_body["status"], "notPublished");

    pause.resume();
    let (status, done) = wait_task(&app, "source", &task).await;
    assert_eq!(
        (status, done["status"].clone()),
        (StatusCode::OK, json!("published")),
        "{done}"
    );
    let after = ids(&state, "destination");
    // Invariant: an acknowledged destination write is never lost by the move.
    if destination_write.0.is_success() {
        assert!(
            after.contains(&"late_destination".to_string()),
            "acknowledged write lost: {after:?}"
        );
    }
    let settings_task = if settings.0.is_success() {
        Some(wait_task(&app, "destination", &settings.1["taskID"]).await)
    } else {
        None
    };
    eprintln!("D after move: destination ids {after:?}; settings task {settings_task:?}");
    assert_eq!(
        destination_write.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "{destination_write:?}"
    );
    assert_eq!(
        source_write.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "{source_write:?}"
    );
    state.manager.drain_all_write_queues().await.unwrap();
}

/// D. A second move and a copy of the same pair while the first runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_move_and_copy_of_same_pair_during_pending_move() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    let pause = Arc::new(MoveTestPause::default());
    state
        .manager
        .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
    let (_, first, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination"}),
    )
    .await;
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();

    let second = tokio::spawn({
        let app = app.clone();
        async move {
            post_move(
                &app,
                json!({"operation":"move","destination":"destination"}),
            )
            .await
        }
    });
    let copy = tokio::spawn({
        let app = app.clone();
        async move {
            post_move(
                &app,
                json!({"operation":"copy","destination":"destination","requireSource":true}),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let second_answered_while_held = second.is_finished();
    let copy_answered_while_held = copy.is_finished();
    pause.resume();
    let first_task = wait_task(&app, "source", &first["taskID"]).await;
    let (second_status, second_body, _) = timeout(Duration::from_secs(20), second)
        .await
        .unwrap()
        .unwrap();
    let (copy_status, copy_body, _) = timeout(Duration::from_secs(20), copy)
        .await
        .unwrap()
        .unwrap();
    let second_task = if second_status.is_success() {
        Some(wait_task(&app, "source", &second_body["taskID"]).await)
    } else {
        None
    };
    eprintln!(
        "D first move task {first_task:?}; destination ids {:?}; source exists {}",
        ids(&state, "destination"),
        tmp.path().join("source").exists()
    );
    eprintln!(
        "D second move: answered while held {second_answered_while_held}; {second_status} {second_body}; task {second_task:?}"
    );
    eprintln!(
        "D copy same pair: answered while held {copy_answered_while_held}; {copy_status} {copy_body}"
    );
    assert_eq!(first_task.1["status"], "published", "{first_task:?}");
    assert_eq!(
        second_task.unwrap().1["status"],
        "published",
        "a second move finds no source: no-op"
    );
    assert_eq!(copy_body["copied"], json!(false), "{copy_body}");
    assert!(
        !second_answered_while_held && !copy_answered_while_held,
        "both wait for the first move's fences"
    );
    assert_eq!(
        ids(&state, "destination"),
        ["new"],
        "the destination ends with the first move's content"
    );
    state.manager.drain_all_write_queues().await.unwrap();
}

/// D. DELETE of either index while the move runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_of_either_index_during_pending_move() {
    for victim in ["destination", "source"] {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        populated(&state, "source", &["new"]).await;
        populated(&state, "destination", &["old"]).await;
        let app = router(state.clone());
        let pause = Arc::new(MoveTestPause::default());
        state
            .manager
            .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
        let (_, first, _) = post_move(
            &app,
            json!({"operation":"move","destination":"destination"}),
        )
        .await;
        timeout(Duration::from_secs(10), pause.reached())
            .await
            .unwrap();
        let deletion = tokio::spawn({
            let app = app.clone();
            async move { send(&app, "DELETE", &format!("/1/indexes/{victim}"), None).await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let answered_while_held = deletion.is_finished();
        // DELETE waits on the process-wide settings queue's single consumer:
        // a settings write to an unrelated index cannot publish meanwhile.
        populated(&state, "unrelated", &["x"]).await;
        let (_, unrelated) = send(
            &app,
            "POST",
            "/1/indexes/unrelated/settings",
            Some(json!({"hitsPerPage":3})),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (_, unrelated_during) = read_task(&app, "unrelated", &unrelated["taskID"]).await;
        pause.resume();
        let task = wait_task(&app, "source", &first["taskID"]).await;
        let (status, body) = timeout(Duration::from_secs(20), deletion)
            .await
            .unwrap()
            .unwrap();
        eprintln!(
            "D delete {victim}: answered while held {answered_while_held}; {status} {body}; move task {task:?}; destination exists {}",
            tmp.path().join("destination").exists()
        );
        eprintln!("D delete {victim}: unrelated settings task while held {unrelated_during}");
        assert_eq!(task.1["status"], "published", "{victim}");
        assert!(!answered_while_held, "DELETE waits for the move's fences");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            unrelated_during["status"], "notPublished",
            "settings queue is blocked"
        );
        assert_eq!(
            wait_task(&app, "unrelated", &unrelated["taskID"]).await.1["status"],
            "published"
        );
        match victim {
            "destination" => assert!(
                !tmp.path().join("destination").exists(),
                "move, then delete"
            ),
            _ => assert_eq!(
                ids(&state, "destination"),
                ["new"],
                "the move took the source first"
            ),
        }
        state.manager.drain_all_write_queues().await.unwrap();
    }
}

/// E. requireSource with a missing source: a defined failed task (400).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_move_require_source_missing_fails_the_task_with_400() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    let (status, body, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination","requireSource":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, failed) = wait_task(&app, "source", &body["taskID"]).await;
    eprintln!("E missing source: {status} {failed}");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["message"], "The move failed.");
    assert_eq!(failed["code"], "move_failed");
    assert!(
        matches!(state.manager.get_task(&body["taskID"].to_string()).unwrap().status,
        flapjack::TaskStatus::Failed(message) if message.starts_with(MOVE_FAILED_PREFIX))
    );
    assert_eq!(ids(&state, "destination"), ["old"]);
}

/// Unrestricted requests retain main's admission: settings need not be read
/// for scope, so an unreadable source fails the task during staging.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_move_unrestricted_unreadable_settings_keeps_main_admission() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let settings = tmp.path().join("source/settings.json");
    let saved = tmp.path().join("saved-settings.json");
    std::fs::rename(&settings, &saved).unwrap();
    std::os::unix::fs::symlink("settings.json", &settings).unwrap();
    let app = router(state.clone());
    let (status, body, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, failed) = wait_task(&app, "source", &body["taskID"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["code"], "move_failed");
    assert_eq!(move_records(tmp.path()), 1);
    std::fs::remove_file(&settings).unwrap();
    std::fs::rename(saved, settings).unwrap();
    assert_eq!(ids(&state, "destination"), ["old"]);
    assert_eq!(ids(&state, "source"), ["new"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E. A file outside settings can still fail after admission during staging:
/// retain the defined failed task and both-index no-effect proof.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_move_staging_failure_fails_the_task_and_keeps_both_indexes() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let unreadable = tmp.path().join("source/unreadable-sidecar");
    std::os::unix::fs::symlink("unreadable-sidecar", &unreadable).unwrap();
    let app = router(state.clone());
    let (status, body, _) = post_move(
        &app,
        json!({"operation":"move","destination":"destination"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, failed) = wait_task(&app, "source", &body["taskID"]).await;
    std::fs::remove_file(unreadable).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["code"], "move_failed");
    assert_eq!(ids(&state, "destination"), ["old"]);
    assert_eq!(ids(&state, "source"), ["new"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

fn move_body(request_id: Option<&str>) -> Value {
    let mut body = json!({"operation":"move","destination":"destination"});
    if let Some(request_id) = request_id {
        body["requestId"] = json!(request_id);
    }
    body
}

/// The requestId shape the API sends: `<temp uid>:<created_at microseconds>`.
fn api_request_id() -> String {
    format!("{}:{}", "t".repeat(100), 1_764_912_000_123_456_u64)
}

fn move_records(dir: &FsPath) -> usize {
    std::fs::read_dir(dir.join(".settings_tasks"))
        .map(|entries| {
            entries
                .filter(|entry| {
                    let path = entry.as_ref().unwrap().path();
                    path.extension()
                        .is_some_and(|extension| extension == "json")
                        && std::fs::read_to_string(&path)
                            .unwrap()
                            .contains(r#""operation":"move""#)
                })
                .count()
        })
        .unwrap_or(0)
}

fn spawn_move(app: &Router, body: Value) -> tokio::task::JoinHandle<(StatusCode, Value, Duration)> {
    let app = app.clone();
    tokio::spawn(async move { post_move(&app, body).await })
}

async fn fixture(tmp: &TempDir) -> (Arc<AppState>, Router) {
    let state = TestStateBuilder::new(tmp).build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    (state, app)
}

/// E1. A pending MOVE is readable under both recorded endpoints and the
/// global task route; an unrelated name is never an owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_move_task_is_readable_under_both_recorded_endpoints() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let pause = Arc::new(MoveTestPause::default());
    state
        .manager
        .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
    let (_, body, _) = post_move(&app, move_body(Some(&api_request_id()))).await;
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();
    let task = &body["taskID"];
    let (status, pending) = read_task(&app, "source", task).await;
    assert_eq!(
        (status, pending["status"].clone()),
        (StatusCode::OK, json!("notPublished"))
    );
    let (status, global) = send(&app, "GET", &format!("/1/task/{task}"), None).await;
    assert_eq!(
        (status, global["status"].clone()),
        (StatusCode::OK, json!("notPublished"))
    );
    let (status, destination) = read_task(&app, "destination", task).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(destination, pending);
    assert_eq!(
        read_task(&app, "source_other", task).await.0,
        StatusCode::NOT_FOUND
    );
    pause.resume();
    assert_eq!(
        wait_task(&app, "source", task).await.1["status"],
        "published"
    );
    let (status, destination) = read_task(&app, "destination", task).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(destination["status"], "published");
    assert_eq!(
        read_task(&app, "source_other", task).await.0,
        StatusCode::NOT_FOUND
    );
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E2. Same requestId while the first request still waits for the fences:
/// neither answers before the fences; both get the same task; one move ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_request_id_while_pending_waits_for_the_fences_and_gets_the_same_task() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let pause = Arc::new(MoveTestPause::default());
    state.manager.set_move_test_hook(
        MoveTestStep::BeforeFences,
        MoveTestAction::Pause(pause.clone()),
    );
    let id = api_request_id();
    let first = spawn_move(&app, move_body(Some(&id)));
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();
    let repeat = spawn_move(&app, move_body(Some(&id)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !first.is_finished() && !repeat.is_finished(),
        "no answer before the fences"
    );
    pause.resume();
    let (first_status, first, _) = timeout(Duration::from_secs(10), first)
        .await
        .unwrap()
        .unwrap();
    let (repeat_status, repeat, _) = timeout(Duration::from_secs(10), repeat)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (first_status, repeat_status),
        (StatusCode::OK, StatusCode::OK)
    );
    assert_eq!(first["taskID"], repeat["taskID"]);
    assert_eq!(
        wait_task(&app, "source", &first["taskID"]).await.1["status"],
        "published"
    );
    assert_eq!(move_records(tmp.path()), 1);
    assert_eq!(ids(&state, "destination"), ["new"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E2. Same requestId after the move published: the same task, at once,
/// and no second move (the source is gone; requireSource would fail a new one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_request_id_after_publish_gets_the_same_published_task() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let mut body = move_body(Some("after-publish"));
    body["requireSource"] = json!(true);
    let (_, first, _) = post_move(&app, body.clone()).await;
    assert_eq!(
        wait_task(&app, "source", &first["taskID"]).await.1["status"],
        "published"
    );
    let (status, repeat, elapsed) = post_move(&app, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeat["taskID"], first["taskID"]);
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_eq!(
        read_task(&app, "source", &repeat["taskID"]).await.1["status"],
        "published"
    );
    assert_eq!(move_records(tmp.path()), 1);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E2. Same requestId after a failed move: the same failed task (400).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_request_id_after_failure_gets_the_same_failed_task() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    let mut body = move_body(Some("after-failure"));
    body["requireSource"] = json!(true);
    let (_, first, _) = post_move(&app, body.clone()).await;
    assert_eq!(
        wait_task(&app, "source", &first["taskID"]).await.0,
        StatusCode::BAD_REQUEST
    );
    populated(&state, "source", &["late"]).await;
    let (status, repeat, _) = post_move(&app, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeat["taskID"], first["taskID"]);
    let (status, failed) = read_task(&app, "source", &repeat["taskID"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(
        ids(&state, "destination"),
        ["old"],
        "a repeat never starts a second move"
    );
    assert_eq!(ids(&state, "source"), ["late"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E2. Same requestId after a restart: the map is rebuilt from the records.
#[test]
fn same_request_id_after_a_restart_gets_the_same_task() {
    let tmp = TempDir::new().unwrap();
    let first_runtime = runtime();
    let task = first_runtime.block_on(async {
        let (state, app) = fixture(&tmp).await;
        let (_, first, _) = post_move(&app, move_body(Some(&api_request_id()))).await;
        assert_eq!(
            wait_task(&app, "source", &first["taskID"]).await.1["status"],
            "published"
        );
        state.manager.drain_all_write_queues().await.unwrap();
        first["taskID"].clone()
    });
    first_runtime.shutdown_timeout(Duration::from_secs(1));
    let second = runtime();
    second.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        populated(&state, "source", &["refilled"]).await;
        let app = router(state.clone());
        let (status, repeat, _) = post_move(&app, move_body(Some(&api_request_id()))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(repeat["taskID"], task);
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        assert_eq!(ids(&state, "destination"), ["new"], "no second move");
        state.manager.drain_all_write_queues().await.unwrap();
    });
    second.shutdown_timeout(Duration::from_secs(1));
}

/// E2. Same requestId naming a different pair: 400, no record, no effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_request_id_with_a_different_pair_is_400() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    populated(&state, "other", &["other"]).await;
    let (_, first, _) = post_move(&app, move_body(Some("pair"))).await;
    wait_task(&app, "source", &first["taskID"]).await;
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/other/operation",
        Some(json!({"operation":"move","destination":"destination","requestId":"pair"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(move_records(tmp.path()), 1);
    assert_eq!(ids(&state, "other"), ["other"]);
    assert_eq!(ids(&state, "destination"), ["new"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E2. Two simultaneous first requests with one requestId run one move.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_simultaneous_first_requests_with_one_request_id_run_one_move() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let id = api_request_id();
    let racers = (0..8)
        .map(|_| spawn_move(&app, move_body(Some(&id))))
        .collect::<Vec<_>>();
    let mut tasks = Vec::new();
    for racer in racers {
        let (status, body, _) = racer.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        tasks.push(body["taskID"].clone());
    }
    assert!(tasks.iter().all(|task| *task == tasks[0]), "{tasks:?}");
    assert_eq!(
        wait_task(&app, "source", &tasks[0]).await.1["status"],
        "published"
    );
    assert_eq!(move_records(tmp.path()), 1);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E3. A finished move record and its requestId are kept 24 hours after the
/// move finishes, then removed when a new move record is written; a later
/// request with that id starts a new move.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_move_record_is_removed_24_hours_after_it_finishes() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let (_, first, _) = post_move(&app, move_body(Some("expiring"))).await;
    wait_task(&app, "source", &first["taskID"]).await;
    let hour = Duration::from_secs(3600);
    state
        .manager
        .prune_finished_moves_at(std::time::SystemTime::now() + 23 * hour)
        .unwrap();
    assert_eq!(move_records(tmp.path()), 1, "kept for 24 hours");
    // Finish times are kept in memory after the first load.
    state.manager.age_finished_moves_for_test(25 * hour);
    // Writing another move record removes the expired one and its id.
    populated(&state, "source", &["second"]).await;
    let (_, second, _) = post_move(&app, move_body(Some("another"))).await;
    wait_task(&app, "source", &second["taskID"]).await;
    assert_eq!(move_records(tmp.path()), 1);
    populated(&state, "source", &["third"]).await;
    let (_, again, _) = post_move(&app, move_body(Some("expiring"))).await;
    assert_ne!(
        again["taskID"], first["taskID"],
        "the expired id starts a new move"
    );
    wait_task(&app, "source", &again["taskID"]).await;
    assert_eq!(ids(&state, "destination"), ["third"]);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// Move every finished move record's finish time `age` into the past.
fn age_finished_moves(dir: &FsPath, age: Duration) {
    for entry in std::fs::read_dir(dir.join(".settings_tasks")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if let Some(finished) = record["intent"]["finishedAtMs"].as_u64() {
            record["intent"]["finishedAtMs"] = json!(finished - age.as_millis() as u64);
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        }
    }
}

/// E3. An expired finished move record is removed at startup.
#[test]
fn expired_finished_move_record_is_removed_at_startup() {
    let tmp = TempDir::new().unwrap();
    let first = runtime();
    first.block_on(async {
        let (state, app) = fixture(&tmp).await;
        let (_, body, _) = post_move(&app, move_body(Some("startup-expiry"))).await;
        wait_task(&app, "source", &body["taskID"]).await;
        state.manager.drain_all_write_queues().await.unwrap();
    });
    first.shutdown_timeout(Duration::from_secs(1));
    age_finished_moves(tmp.path(), Duration::from_secs(25 * 3600));
    let second = runtime();
    second.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        assert_eq!(move_records(tmp.path()), 0);
    });
    second.shutdown_timeout(Duration::from_secs(1));
}

/// E4. Taking the release write fence while a move runs waits until the
/// move's final record is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_write_fence_taken_during_a_move_waits_for_it() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let pause = Arc::new(MoveTestPause::default());
    state
        .manager
        .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
    let (_, body, _) = post_move(&app, move_body(None)).await;
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();
    let (fence, watcher, task) = (
        state.global_mutation_fence.clone(),
        state.clone(),
        body["taskID"].to_string(),
    );
    // The move's status at the instant the fence is held.
    let acquiring = tokio::spawn(async move {
        fence.acquire("release-during-move").await.unwrap();
        watcher.manager.get_task(&task).unwrap().status
    });
    // Once the acquire has reached the lock no new permit is admitted: either
    // it waits behind the move's permit or (broken) it already holds the lock.
    timeout(Duration::from_secs(10), async {
        while state.global_mutation_fence.try_admit_mutation().is_ok() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    pause.resume();
    assert_eq!(
        timeout(Duration::from_secs(20), acquiring)
            .await
            .unwrap()
            .unwrap(),
        flapjack::TaskStatus::Succeeded,
        "the fence is held only after the move's final record is written"
    );
    let records = state.manager.settings_task_records().unwrap();
    assert!(records
        .iter()
        .all(|record| record.task.status == flapjack::TaskStatus::Succeeded));
    state
        .global_mutation_fence
        .release("release-during-move")
        .await
        .unwrap();
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E4. Under the release write fence a move is refused before any record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_under_the_release_write_fence_is_refused_without_a_record() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    state
        .global_mutation_fence
        .acquire("release-held")
        .await
        .unwrap();
    let (status, body, _) = post_move(&app, move_body(Some("fenced"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(move_records(tmp.path()), 0);
    assert_eq!(ids(&state, "source"), ["new"]);
    state
        .global_mutation_fence
        .release("release-held")
        .await
        .unwrap();
    state.manager.drain_all_write_queues().await.unwrap();
}

/// E4. A pending record at a start under the fence (only a crash with the
/// fence already held could leave one, and the two tests above show the fence
/// cannot be held while a move runs): startup skips replay but loads the
/// saved task, which reads notPublished; a repeat of its requestId gets that
/// same readable task; the old destination is served; the next start without
/// the fence finishes the move.
#[test]
fn restart_under_the_release_write_fence_leaves_a_pending_move_for_the_next_unfenced_start() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child(tmp.path(), MoveTestStep::BeforeFences);
    let task = recorded_task(tmp.path());
    let fenced_start = runtime();
    fenced_start.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        state
            .global_mutation_fence
            .acquire("release-restart")
            .await
            .unwrap();
        assert!(crate::server::run_pre_serve_barrier(&state)
            .await
            .unwrap()
            .is_empty());
        let app = router(state.clone());
        let (status, pending) = read_task(&app, "source", &task).await;
        assert_eq!(
            (status, pending["status"].clone()),
            (StatusCode::OK, json!("notPublished")),
            "{pending}: replay was skipped, the saved task is still readable"
        );
        assert_eq!(ids(&state, "destination"), ["old"]);
        state
            .global_mutation_fence
            .release("release-restart")
            .await
            .unwrap();
        let (status, repeat, _) = post_move(
            &app,
            json!({"operation":"move","destination":"destination","requestId":"kill:1"}),
        )
        .await;
        assert_eq!(
            (status, repeat["taskID"].clone()),
            (StatusCode::OK, task.clone())
        );
        assert_eq!(read_task(&app, "source", &task).await.0, StatusCode::OK);
        state.manager.drain_all_write_queues().await.unwrap();
    });
    fenced_start.shutdown_timeout(Duration::from_secs(1));
    let unfenced = runtime();
    unfenced.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = router(state.clone());
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
        state.manager.drain_all_write_queues().await.unwrap();
    });
    unfenced.shutdown_timeout(Duration::from_secs(1));
}

/// E4. A start under the release write fence loads saved task records from
/// disk: a finished move reads `published`, and its requestId still names it.
#[test]
fn finished_move_reads_published_after_a_start_under_the_release_write_fence() {
    let tmp = TempDir::new().unwrap();
    let first = runtime();
    let task = first.block_on(async {
        let (state, app) = fixture(&tmp).await;
        let (_, body, _) = post_move(&app, move_body(Some("fenced-finished"))).await;
        assert_eq!(
            wait_task(&app, "source", &body["taskID"]).await.1["status"],
            "published"
        );
        state
            .global_mutation_fence
            .acquire("release-finished")
            .await
            .unwrap();
        state.manager.drain_all_write_queues().await.unwrap();
        body["taskID"].clone()
    });
    first.shutdown_timeout(Duration::from_secs(1));
    let fenced_start = runtime();
    fenced_start.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = router(state.clone());
        let (status, done) = read_task(&app, "source", &task).await;
        assert_eq!(
            (status, done["status"].clone()),
            (StatusCode::OK, json!("published")),
            "{done}"
        );
        let (status, global) = send(&app, "GET", &format!("/1/task/{task}"), None).await;
        assert_eq!(
            (status, global["status"].clone()),
            (StatusCode::OK, json!("published"))
        );
        state
            .global_mutation_fence
            .release("release-finished")
            .await
            .unwrap();
        let (status, repeat, _) = post_move(&app, move_body(Some("fenced-finished"))).await;
        assert_eq!(
            (status, repeat["taskID"].clone()),
            (StatusCode::OK, task.clone())
        );
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        state.manager.drain_all_write_queues().await.unwrap();
    });
    fenced_start.shutdown_timeout(Duration::from_secs(1));
}

/// E8. Measurement, not a gate. `MOVE_TIMING_RECORDS` sets the fixture size;
/// `MOVE_TIMING_DIR` points at a data folder that already holds `source` and
/// `destination` (it is left with both again). Prints the answer time with a
/// write to the destination in flight, the time to published, and the startup
/// delay with a move pending.
#[test]
#[ignore = "measurement"]
fn pending_move_timing() {
    let records: usize = std::env::var("MOVE_TIMING_RECORDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000);
    let owned = TempDir::new().unwrap();
    let dir = std::env::var("MOVE_TIMING_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| owned.path().to_path_buf());
    let first = runtime();
    first.block_on(async {
        let state = TestStateBuilder::at_path(&dir).build_shared();
        if !dir.join("source").exists() {
            build_timing_fixture(&state, records).await;
        }
        let bytes: u64 = tree_bytes(&dir.join("source"))
            .values()
            .map(|v| v.len() as u64)
            .sum();
        let app = router(state.clone());
        // Writers keep the destination's queue busy: the move arrives while
        // accepted batches are still indexing, and its answer waits for them
        // to drain behind the fences. Later batches get 503.
        let batch = |round: usize| {
            json!({"requests": (0..10_000)
                .map(|i| json!({"action":"addObject","body":{"objectID":format!("w{round}_{i}"),"name":"Item"}}))
                .collect::<Vec<_>>()})
        };
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer = {
            let (app, accepted) = (app.clone(), accepted.clone());
            tokio::spawn(async move {
                for round in 0.. {
                    let (status, body) =
                        send(&app, "POST", "/1/indexes/destination/batch", Some(batch(round))).await;
                    if status != StatusCode::OK {
                        return (status, body);
                    }
                    accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                unreachable!()
            })
        };
        while accepted.load(std::sync::atomic::Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let started = Instant::now();
        let (status, body, answer) = post_move(&app, move_body(Some("timing"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, done) = wait_task(&app, "source", &body["taskID"]).await;
        assert_eq!(done["status"], "published");
        let published = started.elapsed();
        let refused = writer.await.unwrap();
        eprintln!(
            "E8 source_bytes={bytes} answer_with_write_in_flight_ms={} published_ms={} batches_accepted={} then={:?}",
            answer.as_millis(),
            published.as_millis(),
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            refused
        );
        // Recreate the source and leave one move accepted but never run.
        state
            .manager
            .copy_index("destination", "source", None)
            .await
            .unwrap();
        drop(
            state
                .manager
                .accept_pending_move("source", "destination", false, None, None)
                .unwrap(),
        );
        state.manager.drain_all_write_queues().await.unwrap();
    });
    first.shutdown_timeout(Duration::from_secs(5));
    let second = runtime();
    second.block_on(async {
        let state = TestStateBuilder::at_path(&dir).build_shared();
        let started = Instant::now();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        eprintln!(
            "E8 startup_with_pending_move_ms={}",
            started.elapsed().as_millis()
        );
        state
            .manager
            .copy_index("destination", "source", None)
            .await
            .unwrap();
        state.manager.drain_all_write_queues().await.unwrap();
    });
    second.shutdown_timeout(Duration::from_secs(5));
}

async fn build_timing_fixture(state: &Arc<AppState>, records: usize) {
    state.manager.create_tenant("source").unwrap();
    let text = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(8);
    for chunk in (0..records).collect::<Vec<_>>().chunks(10_000) {
        state
            .manager
            .add_documents_sync(
                "source",
                chunk
                    .iter()
                    .map(|i| {
                        flapjack::Document::from_json(
                            &json!({"objectID":format!("r{i}"),"name":"Item","body":text,"n":i}),
                        )
                        .unwrap()
                    })
                    .collect(),
            )
            .await
            .unwrap();
    }
    drop(
        state
            .manager
            .quiesce_tenant(&"source".to_owned())
            .await
            .unwrap(),
    );
    // Like replaceAllObjects: the destination is about as large as the source.
    state
        .manager
        .copy_index("source", "destination", None)
        .await
        .unwrap();
}

const HOLD: Duration = Duration::from_secs(60);

async fn batch_to(app: &Router, index: &str) -> (StatusCode, Value) {
    send(
        app,
        "POST",
        &format!("/1/indexes/{index}/batch"),
        Some(json!({"requests":[{"action":"addObject","body":{"objectID":"late","name":"Item"}}]})),
    )
    .await
}

/// E9 (1). The pending move records the removed source name for the
/// deleted-index hold exactly as an HTTP DELETE does: a late write through
/// an old route answers the missing-index 404 and creates nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moved_source_name_is_held_like_a_deleted_index() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    state.manager.set_deleted_index_hold(HOLD);
    let (_, body, _) = post_move(&app, move_body(None)).await;
    assert_eq!(
        wait_task(&app, "source", &body["taskID"]).await.1["status"],
        "published"
    );
    let (status, refused) = batch_to(&app, "source").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    state.manager.drain_all_write_queues().await.unwrap();
    assert!(
        !tmp.path().join("source").exists(),
        "the refused write created the index"
    );
    // Expiry behaves as for a DELETE.
    state.manager.age_deleted_index_for_test("source", HOLD);
    assert_eq!(batch_to(&app, "source").await.0, StatusCode::OK);
    state.manager.drain_all_write_queues().await.unwrap();
    assert!(tmp.path().join("source").exists());
}

/// E9 (2). Within the hold, a COPY into the moved source name still brings
/// the name back, and the name then takes writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_into_a_held_moved_source_name_works_and_then_takes_writes() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    state.manager.set_deleted_index_hold(HOLD);
    let (_, body, _) = post_move(&app, move_body(None)).await;
    wait_task(&app, "source", &body["taskID"]).await;
    let (status, copied) = send(
        &app,
        "POST",
        "/1/indexes/destination/operation",
        Some(json!({"operation":"copy","destination":"source"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{copied}");
    let (status, written) = batch_to(&app, "source").await;
    assert_eq!(status, StatusCode::OK, "{written}");
    state.manager.drain_all_write_queues().await.unwrap();
    assert_eq!(ids(&state, "source"), ["late", "new"]);
}

/// E9 (3). With the hold at 0 (the default), a write to the moved source
/// name creates it again, as today.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_hold_at_zero_a_write_recreates_the_moved_source_name() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let (_, body, _) = post_move(&app, move_body(None)).await;
    wait_task(&app, "source", &body["taskID"]).await;
    let (status, written) = batch_to(&app, "source").await;
    assert_eq!(status, StatusCode::OK, "{written}");
    state.manager.drain_all_write_queues().await.unwrap();
    assert_eq!(ids(&state, "source"), ["late"]);
}

/// Make every directory under `root` (and `root`) read-only or writable again.
#[cfg(unix)]
fn set_tree_writable(root: &FsPath, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o700 } else { 0o500 };
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            }
        }
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// W1. Removing the source fails after the commit point: the task still ends
/// `published` (the destination holds the new records), the source is left
/// in place, and a later DELETE of it succeeds.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_removal_failing_after_the_commit_still_publishes_the_move() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let source = tmp.path().join("source");
    let locked = source.clone();
    state.manager.set_move_test_hook(
        MoveTestStep::BeforeSourceRemoval,
        MoveTestAction::Run(Arc::new(move || set_tree_writable(&locked, false))),
    );
    let (_, body, _) = post_move(&app, move_body(Some("removal-fails"))).await;
    let (status, done) = wait_task(&app, "source", &body["taskID"]).await;
    set_tree_writable(&source, true);
    assert_eq!(
        (status, done["status"].clone()),
        (StatusCode::OK, json!("published")),
        "{done}"
    );
    assert_eq!(ids(&state, "destination"), ["new"]);
    assert!(
        source.join("meta.json").is_file(),
        "the source is left in place"
    );
    let (status, deleted) = send(&app, "DELETE", "/1/indexes/source", None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    state.manager.drain_all_write_queues().await.unwrap();
    assert!(!source.exists());
}

/// W2. The final record cannot be written: the process aborts (as for a
/// panic) while the move's fences are still held, and the next start replays
/// the move to `published` before any write is accepted.
#[test]
fn final_record_write_failure_aborts_and_startup_replay_publishes() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child_with(tmp.path(), MoveTestStep::BeforeTaskRecord, "record_fails");
    let task = recorded_task_in(&tmp.path().join("held-record"));
    let record = format!("{task}.json");
    std::fs::remove_dir(tmp.path().join(".settings_tasks").join(&record)).unwrap();
    std::fs::rename(
        tmp.path().join("held-record").join(&record),
        tmp.path().join(".settings_tasks").join(&record),
    )
    .unwrap();
    std::fs::remove_dir(tmp.path().join("held-record")).unwrap();
    let restarted = runtime();
    restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = router(state.clone());
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
        assert!(!tmp.path().join("source").exists());
        state.manager.drain_all_write_queues().await.unwrap();
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
}

/// W4. Accepting a move reads no record files: the request ids and finish
/// times are kept in memory after the first load. An unreadable record file
/// placed after that load would fail any accept that still scanned them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepting_a_move_does_not_scan_saved_records() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let (_, first, _) = post_move(&app, move_body(Some("first"))).await;
    wait_task(&app, "source", &first["taskID"]).await;
    std::fs::write(tmp.path().join(".settings_tasks/1.json"), b"not a record").unwrap();
    populated(&state, "source", &["second"]).await;
    let (status, second, _) = post_move(&app, move_body(Some("second"))).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        wait_task(&app, "source", &second["taskID"]).await.1["status"],
        "published"
    );
    std::fs::remove_file(tmp.path().join(".settings_tasks/1.json")).unwrap();
    state.manager.drain_all_write_queues().await.unwrap();
}

/// B1. In-memory task retention trims by name prefix, so writes to a primary
/// `prod` evict the move task of its temp `prod_tmp_1`. The task still reads
/// from its saved record, and a repeat `requestId` returns it, readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_task_evicted_from_memory_reads_from_its_record() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "prod_tmp_1", &["new"]).await;
    populated(&state, "prod", &["old"]).await;
    let app = router(state.clone());
    let body = json!({"operation":"move","destination":"prod","requestId":"evicted"});
    let (_, moved) = send(
        &app,
        "POST",
        "/1/indexes/prod_tmp_1/operation",
        Some(body.clone()),
    )
    .await;
    let task = moved["taskID"].clone();
    assert_eq!(
        wait_task(&app, "prod_tmp_1", &task).await.1["status"],
        "published"
    );
    for i in 0..1_001 {
        state
            .manager
            .add_documents(
                "prod",
                vec![flapjack::Document::from_json(
                    &json!({"objectID":format!("w{i}"),"name":"Item"}),
                )
                .unwrap()],
            )
            .unwrap();
        if i % 100 == 99 {
            state.manager.drain_all_write_queues().await.unwrap();
        }
    }
    state.manager.drain_all_write_queues().await.unwrap();
    let (status, read) = read_task(&app, "prod_tmp_1", &task).await;
    assert_eq!(
        (status, read["status"].clone()),
        (StatusCode::OK, json!("published")),
        "{read}"
    );
    let (status, repeat) = send(&app, "POST", "/1/indexes/prod_tmp_1/operation", Some(body)).await;
    assert_eq!(
        (status, repeat["taskID"].clone()),
        (StatusCode::OK, task.clone()),
        "{repeat}"
    );
    assert_eq!(
        read_task(&app, "prod_tmp_1", &task).await.1["status"],
        "published"
    );
}

/// B2. Killed after the fences are released and before the job ends: the
/// record is already terminal on disk, and the next start does not replay it.
#[test]
fn move_killed_after_its_fences_dropped_has_a_terminal_record() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child(tmp.path(), MoveTestStep::AfterFences);
    let task = recorded_task(tmp.path());
    let path = tmp
        .path()
        .join(".settings_tasks")
        .join(format!("{task}.json"));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["task"]["status"], "succeeded", "{saved}");
    let before = std::fs::read(&path).unwrap();
    let restarted = runtime();
    restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = router(state.clone());
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
        state.manager.drain_all_write_queues().await.unwrap();
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "no replay rewrote the record"
    );
}

/// B2. The commit mark cannot be written: the process aborts while both
/// fences are held (no write can be accepted after the commit), and the next
/// start replays the whole move from the intact source to `published`.
#[test]
fn commit_mark_failure_aborts_and_startup_replay_publishes() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child_with(tmp.path(), MoveTestStep::BeforeCommitMark, "record_fails");
    let task = recorded_task_in(&tmp.path().join("held-record"));
    let record = format!("{task}.json");
    std::fs::remove_dir(tmp.path().join(".settings_tasks").join(&record)).unwrap();
    std::fs::rename(
        tmp.path().join("held-record").join(&record),
        tmp.path().join(".settings_tasks").join(&record),
    )
    .unwrap();
    std::fs::remove_dir(tmp.path().join("held-record")).unwrap();
    assert!(
        tmp.path().join("source").exists(),
        "nothing removed before the mark"
    );
    let restarted = runtime();
    restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = router(state.clone());
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        assert_eq!(ids(&state, "destination"), ["new1", "new2"]);
        assert!(!tmp.path().join("source").exists());
        state.manager.drain_all_write_queues().await.unwrap();
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
}

/// W3. A start under the release write fence skips a record it cannot read
/// instead of failing; the good finished move beside it reads `published`.
#[test]
fn start_under_the_fence_skips_an_unreadable_record() {
    let tmp = TempDir::new().unwrap();
    let first = runtime();
    let task = first.block_on(async {
        let (state, app) = fixture(&tmp).await;
        let (_, body, _) = post_move(&app, move_body(Some("beside-bad"))).await;
        wait_task(&app, "source", &body["taskID"]).await;
        state
            .global_mutation_fence
            .acquire("release-bad")
            .await
            .unwrap();
        state.manager.drain_all_write_queues().await.unwrap();
        body["taskID"].clone()
    });
    first.shutdown_timeout(Duration::from_secs(1));
    std::fs::write(tmp.path().join(".settings_tasks/1.json"), b"not a record").unwrap();
    let fenced_start = runtime();
    fenced_start.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = router(state.clone());
        assert_eq!(
            read_task(&app, "source", &task).await.1["status"],
            "published"
        );
        state
            .global_mutation_fence
            .release("release-bad")
            .await
            .unwrap();
        state.manager.drain_all_write_queues().await.unwrap();
    });
    fenced_start.shutdown_timeout(Duration::from_secs(1));
}

/// HA native moves keep the router's fixed refusal, including requestId.
/// The typed handler now owns that refusal after destination authorization.
#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn request_id_on_an_ha_host_keeps_fixed_refusal() {
    use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
    use wiremock::{
        matchers::{method, query_param},
        Mock, MockServer, ResponseTemplate,
    };
    let _env = ENV_MUTEX.lock().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(query_param("list-type", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ListBucketResult><Name>admission</Name><IsTruncated>false</IsTruncated></ListBucketResult>"))
        .with_priority(1).mount(&server).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .with_priority(2)
        .mount(&server)
        .await;
    let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
    let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "admission");
    let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
    let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
    let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
    let _identities = EnvVarRestoreGuard::set(
        "FLAPJACK_HA_INDEX_IDENTITIES",
        r#"{"docs":"move-request-id"}"#,
    );
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    state.manager.create_tenant("docs").unwrap();
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.prepare_registrations(tmp.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let app = router(state.clone());
    let (status, body) = send(
        &app,
        "POST",
        "/1/indexes/docs/operation",
        Some(json!({"operation":"move","destination":"moved","requestId":"ha:1"})),
    )
    .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::CONFLICT,
            json!({"message":"This operation is not available on a high-availability index","status":409})
        )
    );

    assert_eq!(move_records(tmp.path()), 0);
    assert!(!tmp.path().join("moved").exists());
}

/// W6. While a release fence waits for the job, the move's replication row
/// still reaches the peer: the job appends it under its own permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replication_row_is_sent_while_a_release_fence_waits_for_the_job() {
    use flapjack_replication::{
        config::{NodeConfig, PeerConfig},
        manager::ReplicationManager,
    };
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let peer = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/internal/replicate"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            let seq = body["ops"].as_array().unwrap().last().unwrap()["seq"]
                .as_u64()
                .unwrap();
            ResponseTemplate::new(200)
                .set_body_json(json!({"tenant_id":body["tenant_id"],"acked_seq":seq}))
        })
        .mount(&peer)
        .await;
    let tmp = TempDir::new().unwrap();
    let replication = ReplicationManager::new(
        NodeConfig {
            node_id: "move-test".into(),
            bind_addr: "127.0.0.1:7700".into(),
            advertise_addr: None,
            bootstrap_peer: None,
            peers: vec![PeerConfig {
                node_id: "peer".into(),
                addr: peer.uri(),
            }],
        },
        None,
        tmp.path().to_owned(),
    );
    let state = TestStateBuilder::new(&tmp)
        .with_replication_manager(replication)
        .build_shared();
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let app = router(state.clone());
    let pause = Arc::new(MoveTestPause::default());
    state.manager.set_move_test_hook(
        MoveTestStep::AfterFences,
        MoveTestAction::Pause(pause.clone()),
    );
    let (_, body, _) = post_move(&app, move_body(None)).await;
    timeout(Duration::from_secs(10), pause.reached())
        .await
        .unwrap();
    let fence = state.global_mutation_fence.clone();
    let acquiring = tokio::spawn(async move { fence.acquire("release-replication").await });
    timeout(Duration::from_secs(10), async {
        while state.global_mutation_fence.try_admit_mutation().is_ok() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    pause.resume();
    timeout(Duration::from_secs(20), acquiring)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        read_task(&app, "source", &body["taskID"]).await.1["status"],
        "published"
    );
    let sent = peer
        .received_requests()
        .await
        .unwrap()
        .iter()
        .flat_map(|request| {
            let body: Value = request.body_json().unwrap();
            body["ops"].as_array().cloned().unwrap_or_default()
        })
        .filter(|op| op["op_type"] == "move_index")
        .count();
    assert_eq!(sent, 1, "the move's replication row reached the peer");
    state
        .global_mutation_fence
        .release("release-replication")
        .await
        .unwrap();
    state.manager.drain_all_write_queues().await.unwrap();
}

/// The data folder's saved task record for `task`, parsed.
fn saved_record(dir: &FsPath, task: i64) -> Value {
    serde_json::from_slice(
        &std::fs::read(dir.join(format!(".settings_tasks/{task}.json"))).unwrap(),
    )
    .unwrap()
}

/// Round 3 B1. The task counter starts at the clock; a start, fenced or not,
/// raises it above every saved record id (file names count, so an unreadable
/// record under the fence counts too). Otherwise a new task can take a saved
/// move's number: a new move would overwrite its record.
#[test]
fn start_raises_task_ids_above_saved_records() {
    for fenced in [false, true] {
        let tmp = TempDir::new().unwrap();
        let first = runtime();
        let finished = first.block_on(async {
            let (state, app) = fixture(&tmp).await;
            let (_, body, _) = post_move(&app, move_body(Some("saved"))).await;
            wait_task(&app, "source", &body["taskID"]).await;
            if fenced {
                state
                    .global_mutation_fence
                    .acquire("release-ids")
                    .await
                    .unwrap();
            }
            state.manager.drain_all_write_queues().await.unwrap();
            body["taskID"].as_i64().unwrap()
        });
        first.shutdown_timeout(Duration::from_secs(1));
        // Renumber the saved move far above the clock, as a busy earlier
        // process or a clock step back would leave it.
        let saved = finished + 1_000_000_000;
        let mut record = saved_record(tmp.path(), finished);
        record["task"]["numeric_id"] = json!(saved);
        let records = tmp.path().join(".settings_tasks");
        std::fs::remove_file(records.join(format!("{finished}.json"))).unwrap();
        std::fs::write(
            records.join(format!("{saved}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let unreadable = records.join(format!("{}.json", saved + 5));
        let highest = if fenced {
            std::fs::write(&unreadable, b"not a record").unwrap();
            saved + 5
        } else {
            saved
        };
        let restarted = runtime();
        restarted.block_on(async {
            let state = TestStateBuilder::new(&tmp).build_shared();
            crate::server::run_pre_serve_barrier(&state).await.unwrap();
            if fenced {
                std::fs::remove_file(&unreadable).unwrap();
                state
                    .global_mutation_fence
                    .release("release-ids")
                    .await
                    .unwrap();
            }
            let app = router(state.clone());
            let (status, write) = batch_to(&app, "destination").await;
            assert_eq!(status, StatusCode::OK, "fenced={fenced}: {write}");
            assert!(
                write["taskID"].as_i64().unwrap() > highest,
                "fenced={fenced}: new task {} must be above saved {highest}",
                write["taskID"]
            );
            populated(&state, "source", &["again"]).await;
            let (_, fresh, _) = post_move(&app, move_body(Some("fresh"))).await;
            assert!(
                fresh["taskID"].as_i64().unwrap() > highest,
                "fenced={fenced}: {fresh}"
            );
            wait_task(&app, "source", &fresh["taskID"]).await;
            assert_eq!(
                saved_record(tmp.path(), saved)["intent"]["requestId"],
                "saved",
                "fenced={fenced}: the saved move's record is not overwritten"
            );
            let (_, repeat, _) = post_move(&app, move_body(Some("saved"))).await;
            assert_eq!(repeat["taskID"], json!(saved), "fenced={fenced}");
            state.manager.drain_all_write_queues().await.unwrap();
        });
        restarted.shutdown_timeout(Duration::from_secs(1));
    }
}

/// Round 3 W4. Removing an expired move record fails with an I/O error other
/// than not-found (here the folder sync after the unlink): it is logged and
/// the entry kept for the next prune. Later moves are still accepted, and an
/// unfenced start still succeeds.
#[test]
fn expired_move_record_that_cannot_be_removed_does_not_block_moves_or_startup() {
    let tmp = TempDir::new().unwrap();
    let records = tmp.path().join(".settings_tasks");
    let first = runtime();
    first.block_on(async {
        let (state, app) = fixture(&tmp).await;
        let (_, body, _) = post_move(&app, move_body(Some("stuck"))).await;
        wait_task(&app, "source", &body["taskID"]).await;
        state
            .manager
            .age_finished_moves_for_test(Duration::from_secs(25 * 3600));
        populated(&state, "source", &["second"]).await;
        let fault = flapjack::index::fail_next_directory_sync_for_test(&records);
        let (status, second, _) = post_move(&app, move_body(Some("after-stuck"))).await;
        assert!(fault.was_triggered(), "the accept's prune met the fault");
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(
            wait_task(&app, "source", &second["taskID"]).await.1["status"],
            "published"
        );
        state.manager.drain_all_write_queues().await.unwrap();
    });
    first.shutdown_timeout(Duration::from_secs(1));
    age_finished_moves(tmp.path(), Duration::from_secs(25 * 3600));
    let fault = flapjack::index::fail_next_directory_sync_for_test(&records);
    let restarted = runtime();
    let started = restarted.block_on(async {
        let state = TestStateBuilder::new(&tmp).build_shared();
        crate::server::run_pre_serve_barrier(&state)
            .await
            .map(|_| ())
    });
    restarted.shutdown_timeout(Duration::from_secs(1));
    assert!(fault.was_triggered(), "the startup prune met the fault");
    started.unwrap();
}

/// Round 3 W5. Task reads show `published` only after the move's replication
/// row is in the destination's oplog: a search right after `published` must
/// not meet that oplog still being finalized.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn published_is_shown_only_after_the_replication_row() {
    let tmp = TempDir::new().unwrap();
    let (state, app) = fixture(&tmp).await;
    let seen = Arc::new(std::sync::Mutex::new(None::<bool>));
    let (manager, row_seen) = (state.manager.clone(), seen.clone());
    state.manager.set_move_test_hook(
        MoveTestStep::ShowPublished,
        MoveTestAction::Run(Arc::new(move || {
            let rows = manager
                .get_existing_oplog("destination")
                .unwrap()
                .map(|oplog| oplog.read_since(0).unwrap())
                .unwrap_or_default();
            *row_seen.lock().unwrap() = Some(rows.iter().any(|row| row.op_type == "move_index"));
        })),
    );
    let (_, body, _) = post_move(&app, move_body(None)).await;
    assert_eq!(
        wait_task(&app, "source", &body["taskID"]).await.1["status"],
        "published"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        Some(true),
        "the row is appended before published shows"
    );
    state.manager.drain_all_write_queues().await.unwrap();
}

#[path = "move_read_tests.rs"]
mod move_read_tests;

#[path = "move_gap_read_tests.rs"]
mod move_gap_read_tests;

/// The stock client's orders after an index leaves the namespace:
/// replaceAllObjects waits on the MOVE task under the temp name the move just
/// removed, and deleteIndex waits on its own task under the deleted name. Both
/// read `published` once done, and a record write that finished just before
/// still reads `published` (task retention keeps a retired name's tasks).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tasks_of_a_moved_away_or_deleted_index_still_read_published() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = router(state.clone());
    for (name, leave) in [("source", "move"), ("gone", "delete")] {
        let (status, written) = send(
            &app,
            "POST",
            &format!("/1/indexes/{name}/batch"),
            Some(json!({"requests":[{"action":"addObject","body":{"objectID":"one","name":"Item"}}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{leave}: {written}");
        let write_task = written["taskID"].clone();
        assert_eq!(
            wait_task(&app, name, &write_task).await.1["status"],
            "published"
        );
        let (status, left) = if leave == "move" {
            send(
                &app,
                "POST",
                "/1/indexes/source/operation",
                Some(json!({"operation":"move","destination":"destination"})),
            )
            .await
        } else {
            send(&app, "DELETE", "/1/indexes/gone", None).await
        };
        assert_eq!(status, StatusCode::OK, "{leave}: {left}");
        let (status, done) = wait_task(&app, name, &left["taskID"]).await;
        assert_eq!(
            (status, done["status"].clone()),
            (StatusCode::OK, json!("published")),
            "{leave} task: {done}"
        );
        assert!(
            !tmp.path().join(name).exists(),
            "{leave} left {name} behind"
        );
        let (status, earlier) = read_task(&app, name, &write_task).await;
        assert_eq!(
            (status, earlier["status"].clone()),
            (StatusCode::OK, json!("published")),
            "record write before the {leave}: {earlier}"
        );
    }
    state.manager.drain_all_write_queues().await.unwrap();
}
