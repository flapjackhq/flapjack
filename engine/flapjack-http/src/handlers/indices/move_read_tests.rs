//! Piece E: `GET /1/indexes/{source}/operation?requestId=` answers the task of
//! the move the engine accepted under that request id, or 404
//! `move_request_unknown` when it never accepted that id for that source. The
//! read changes nothing and never waits behind a running move or a fence.
use super::*;

/// The production router (same routes and middleware as a server), no keys.
pub(super) fn served(tmp: &FsPath, state: Arc<AppState>) -> Router {
    crate::router::build_router(
        state,
        None,
        flapjack::analytics::AnalyticsCollector::new(AnalyticsConfig {
            enabled: false,
            data_dir: tmp.join("analytics"),
            flush_interval_secs: 60,
            flush_size: 1000,
            retention_days: 30,
        }),
        Arc::new(crate::middleware::TrustedProxyMatcher::from_optional_csv(None).unwrap()),
        tmp,
        crate::router::RouterConfig {
            cors_mode: crate::startup::CorsMode::LoopbackOnly,
            disable_dashboard: true,
            replication_api_key: None,
            api_profile: crate::api_profile::ApiProfile::Full,
        },
    )
}

async fn read_move(app: &Router, source: &str, request_id: &str) -> (StatusCode, Value) {
    send(
        app,
        "GET",
        &format!("/1/indexes/{source}/operation?requestId={request_id}"),
        None,
    )
    .await
}

fn assert_unknown((status, body): (StatusCode, Value), case: &str) {
    assert_eq!(status, StatusCode::NOT_FOUND, "{case}: {body}");
    assert_eq!(body["code"], "move_request_unknown", "{case}: {body}");
    assert!(body["message"].is_string(), "{case}: {body}");
}

fn assert_known((status, body): (StatusCode, Value), task: &Value, status_text: &str, case: &str) {
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    assert_eq!(&body["taskID"], task, "{case}: {body}");
    assert_eq!(body["status"], status_text, "{case}: {body}");
}

/// The served router needs the analytics engine a server starts with.
pub(super) fn state_at(tmp: &TempDir) -> Arc<AppState> {
    TestStateBuilder::new(tmp).with_analytics().build_shared()
}

/// A source and a destination with one record each.
async fn seeded(tmp: &TempDir) -> (Arc<AppState>, Router) {
    let state = state_at(tmp);
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    let app = served(tmp.path(), state.clone());
    (state, app)
}

/// Restart on the same folder as a server does before it serves.
async fn restarted(tmp: &TempDir) -> (Arc<AppState>, Router) {
    let state = state_at(tmp);
    crate::server::run_pre_serve_barrier(&state).await.unwrap();
    let app = served(tmp.path(), state.clone());
    (state, app)
}

/// Never accepted: 404 `move_request_unknown`, before and after a restart, and
/// the read creates no record.
#[test]
fn unknown_request_id_answers_move_request_unknown() {
    let tmp = TempDir::new().unwrap();
    let first = runtime();
    first.block_on(async {
        let (state, app) = seeded(&tmp).await;
        assert_unknown(read_move(&app, "source", "never-sent").await, "fresh");
        assert_eq!(move_records(tmp.path()), 0, "the read writes nothing");
        state.manager.drain_all_write_queues().await.unwrap();
    });
    first.shutdown_timeout(Duration::from_secs(1));
    let second = runtime();
    second.block_on(async {
        let (state, app) = restarted(&tmp).await;
        assert_unknown(read_move(&app, "source", "never-sent").await, "restart");
        state.manager.drain_all_write_queues().await.unwrap();
    });
    second.shutdown_timeout(Duration::from_secs(1));
}

/// Answered but still running (held after staging, both names fenced): the
/// read answers the task at once, `notPublished`, while the move holds its
/// fences; the wrong
/// source path answers 404. After publishing: `published`, and the same after
/// a restart.
#[test]
fn running_then_published_move_answers_its_task_also_after_restart() {
    let tmp = TempDir::new().unwrap();
    let first = runtime();
    let task = first.block_on(async {
        let (state, app) = seeded(&tmp).await;
        let pause = Arc::new(MoveTestPause::default());
        state
            .manager
            .set_move_test_hook(MoveTestStep::Staged, MoveTestAction::Pause(pause.clone()));
        let (status, body) = send(
            &app,
            "POST",
            "/1/indexes/source/operation",
            Some(move_body(Some("read:running"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        timeout(Duration::from_secs(10), pause.reached())
            .await
            .unwrap();
        // Both names are fenced and the job is held: the read must not wait.
        let running = timeout(
            Duration::from_secs(5),
            read_move(&app, "source", "read:running"),
        )
        .await
        .expect("the read does not wait behind the running move");
        assert_known(running, &body["taskID"], "notPublished", "running");
        assert_unknown(
            read_move(&app, "destination", "read:running").await,
            "accepted for another source",
        );
        pause.resume();
        assert_eq!(
            wait_task(&app, "source", &body["taskID"]).await.1["status"],
            "published"
        );
        assert_known(
            read_move(&app, "source", "read:running").await,
            &body["taskID"],
            "published",
            "published",
        );
        state.manager.drain_all_write_queues().await.unwrap();
        body["taskID"].clone()
    });
    first.shutdown_timeout(Duration::from_secs(1));
    let second = runtime();
    second.block_on(async {
        let (state, app) = restarted(&tmp).await;
        assert_known(
            read_move(&app, "source", "read:running").await,
            &task,
            "published",
            "published, restart",
        );
        assert_unknown(
            read_move(&app, "destination", "read:running").await,
            "another source, restart",
        );
        state.manager.drain_all_write_queues().await.unwrap();
    });
    second.shutdown_timeout(Duration::from_secs(1));
}

/// Running after a restart: a move killed before its fences, restarted under
/// the release write fence (replay skipped), reads `notPublished` and the read
/// is not refused by that fence; the next start finishes it.
#[test]
fn move_left_pending_by_a_restart_answers_its_task_under_the_release_fence() {
    let tmp = TempDir::new().unwrap();
    prepare_kill_fixture(&tmp);
    run_kill_child(tmp.path(), MoveTestStep::BeforeFences);
    let task = recorded_task(tmp.path());
    let fenced = runtime();
    fenced.block_on(async {
        let state = state_at(&tmp);
        state
            .global_mutation_fence
            .acquire("release-read")
            .await
            .unwrap();
        crate::server::run_pre_serve_barrier(&state).await.unwrap();
        let app = served(tmp.path(), state.clone());
        let pending = timeout(Duration::from_secs(5), read_move(&app, "source", "kill:1"))
            .await
            .expect("the read does not wait behind the release write fence");
        assert_known(pending, &task, "notPublished", "pending after restart");
        state
            .global_mutation_fence
            .release("release-read")
            .await
            .unwrap();
        state.manager.drain_all_write_queues().await.unwrap();
    });
    fenced.shutdown_timeout(Duration::from_secs(1));
}

/// Failed (requireSource with a missing source): the task's failure, before
/// and after a restart.
#[test]
fn failed_move_answers_its_task_also_after_restart() {
    let tmp = TempDir::new().unwrap();
    let first = runtime();
    let task = first.block_on(async {
        let state = state_at(&tmp);
        populated(&state, "destination", &["old"]).await;
        let app = served(tmp.path(), state.clone());
        let (status, body) = send(
            &app,
            "POST",
            "/1/indexes/source/operation",
            Some(json!({"operation":"move","destination":"destination","requireSource":true,"requestId":"read:failed"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _) = wait_task(&app, "source", &body["taskID"]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let read = read_move(&app, "source", "read:failed").await;
        assert_eq!(read.0, StatusCode::BAD_REQUEST);
        assert_eq!(read.1, json!({"message":"The move failed.", "status":400, "code":"move_failed"}));
        assert_eq!(state.manager.get_task(&body["taskID"].to_string()).unwrap().numeric_id, body["taskID"].as_i64().unwrap());
        state.manager.drain_all_write_queues().await.unwrap();
        body["taskID"].clone()
    });
    first.shutdown_timeout(Duration::from_secs(1));
    let second = runtime();
    second.block_on(async {
        let (state, app) = restarted(&tmp).await;
        let read = read_move(&app, "source", "read:failed").await;
        assert_eq!(read.0, StatusCode::BAD_REQUEST);
        assert_eq!(
            read.1,
            json!({"message":"The move failed.", "status":400, "code":"move_failed"})
        );
        assert_eq!(
            state
                .manager
                .get_task(&task.to_string())
                .unwrap()
                .numeric_id,
            task.as_i64().unwrap()
        );
        assert_eq!(ids(&state, "destination"), ["old"]);
        state.manager.drain_all_write_queues().await.unwrap();
    });
    second.shutdown_timeout(Duration::from_secs(1));
}

/// A finished move whose task was evicted from the in-memory task map (task
/// retention trims by name prefix, so 1,001 later writes to `prod` evict the
/// task of `prod_tmp_1`) still answers 200 with its status, from its record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicted_finished_move_answers_its_status_from_the_record() {
    let tmp = TempDir::new().unwrap();
    let state = state_at(&tmp);
    populated(&state, "prod_tmp_1", &["new"]).await;
    populated(&state, "prod", &["old"]).await;
    let app = served(tmp.path(), state.clone());
    let (status, moved) = send(
        &app,
        "POST",
        "/1/indexes/prod_tmp_1/operation",
        Some(json!({"operation":"move","destination":"prod","requestId":"read:evicted"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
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
    assert_known(
        read_move(&app, "prod_tmp_1", "read:evicted").await,
        &task,
        "published",
        "evicted from memory",
    );
}
