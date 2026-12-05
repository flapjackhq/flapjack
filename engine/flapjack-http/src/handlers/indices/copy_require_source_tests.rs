use super::*;
use crate::test_helpers::{body_json, TestStateBuilder};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use flapjack::index::manager::publication::{publication_admission_is_fenced, PublicationTarget};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use tempfile::TempDir;
use tokio::{
    task::JoinHandle,
    time::{timeout, Duration},
};
use tower::ServiceExt;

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

fn tree_bytes(root: &FsPath) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &FsPath, directory: &FsPath, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(directory).unwrap() {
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

async fn copy(
    state: Arc<AppState>,
    source: &str,
    destination: &str,
    require_source: Option<bool>,
    scope: Option<Vec<&str>>,
) -> (StatusCode, Value) {
    let mut body = json!({"operation":"copy","destination":destination});
    if let Some(required) = require_source {
        body["requireSource"] = json!(required);
    }
    if let Some(scope) = scope {
        body["scope"] = json!(scope);
    }
    let app = Router::new()
        .route("/1/indexes/:index/operation", post(operation_index))
        .with_state(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/1/indexes/{source}/operation"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (response.status(), body_json(response).await)
}

fn spawn_copy(
    state: Arc<AppState>,
    source: &str,
    destination: &str,
) -> JoinHandle<(StatusCode, Value)> {
    let (source, destination) = (source.to_owned(), destination.to_owned());
    tokio::spawn(async move { copy(state, &source, &destination, Some(true), None).await })
}

async fn reaches_fence(base: &FsPath, name: &str, task: &JoinHandle<(StatusCode, Value)>) {
    let target = PublicationTarget::new(name).unwrap();
    timeout(Duration::from_secs(5), async {
        while !publication_admission_is_fenced(base, &target) && !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        publication_admission_is_fenced(base, &target),
        "copy must fence {name}"
    );
}

fn published(state: &AppState, body: &Value, copied: bool) {
    assert_eq!(body["copied"], copied);
    let task = state
        .manager
        .get_task(&body["taskID"].as_i64().unwrap().to_string())
        .unwrap();
    assert_eq!(task.status, flapjack::types::TaskStatus::Succeeded);
}

#[tokio::test]
async fn require_source_missing_preserves_every_destination_byte_and_replicates_nothing_twice() {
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
            node_id: "copy-test".into(),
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
        .with_replication_manager(replication.clone())
        .build_shared();
    populated(&state, "destination", &["keep-1", "keep-2"]).await;
    let root = tmp.path().join("destination");
    for (name, value) in [
        ("settings.json", json!({"hitsPerPage":17})),
        (
            "rules.json",
            json!([{"objectID":"keep-rule","conditions":[{"pattern":"fixture","anchoring":"contains"}],"consequence":{"params":{}}}]),
        ),
        (
            "synonyms.json",
            json!([{"objectID":"keep-syn","type":"synonym","synonyms":["cobalt","azure"]}]),
        ),
        ("future-resource.json", json!({"keep":true})),
    ] {
        std::fs::write(root.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    }
    // Opening the version store can initialize SQLite bookkeeping. Establish
    // the byte baseline with the destination already readable, before copying.
    assert_eq!(ids(&state, "destination"), ["keep-1", "keep-2"]);
    let before = tree_bytes(&root);
    for attempt in 0..2 {
        let just_before = tree_bytes(&root);
        let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
        assert_eq!(status, StatusCode::OK);
        let after = tree_bytes(&root);
        let changed_initial = before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .collect::<Vec<_>>();
        let changed_copy = just_before
            .keys()
            .chain(after.keys())
            .filter(|path| just_before.get(*path) != after.get(*path))
            .collect::<Vec<_>>();
        assert!(
            after == before,
            "missing-source copy must preserve the whole destination tree; attempt {attempt}, changed since initial: {changed_initial:?}, changed in this copy: {changed_copy:?}"
        );
        assert!(
            !tmp.path().join("ghost").exists(),
            "no source index or oplog may be created"
        );
        assert!(state.manager.get_oplog("ghost").is_none());
        assert_eq!(ids(&state, "destination"), ["keep-1", "keep-2"]);
        published(&state, &body, false);
    }
    assert!(
        tree_bytes(&root) == before,
        "no-op copies and their readbacks must leave destination bytes unchanged"
    );
    assert!(peer.received_requests().await.unwrap().is_empty());
    assert!(replication.get_peer_cursors("ghost").is_none());
    // Prove this fixture really observes the handler's replication child.
    populated(&state, "live", &["source"]).await;
    let (status, body) = copy(state.clone(), "live", "copied", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    published(&state, &body, true);
    timeout(Duration::from_secs(5), async {
        while replication
            .get_peer_cursors("live")
            .and_then(|peers| peers.get("peer").and_then(|p| p.last_acked_seq))
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let requests = peer.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body_json::<Value>().unwrap()["tenant_id"],
        "live"
    );
    assert!(replication.get_peer_cursors("ghost").is_none());
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_missing_does_not_create_a_destination() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    for _ in 0..2 {
        let (status, body) = copy(state.clone(), "ghost", "destination", Some(true), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!tmp.path().join("ghost").exists());
        assert!(!tmp.path().join("destination").exists());
        published(&state, &body, false);
    }
}

#[tokio::test]
async fn require_source_existing_empty_index_still_replaces_destination() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    populated(&state, "source", &[]).await;
    populated(&state, "destination", &["old"]).await;
    let (status, body) = copy(state.clone(), "source", "destination", Some(true), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ids(&state, "destination").is_empty());
    published(&state, &body, true);
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn require_source_absent_or_false_keeps_legacy_missing_source_copy() {
    for required in [None, Some(false)] {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        populated(&state, "destination", &["old"]).await;
        let (status, body) = copy(state.clone(), "ghost", "destination", required, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(ids(&state, "destination").is_empty());
        assert!(body.get("copied").is_none());
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test]
async fn require_source_rejects_scoped_copy_before_any_effect() {
    for required in [true, false] {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        populated(&state, "source", &["source-record"]).await;
        populated(&state, "destination", &["keep-record"]).await;
        assert_eq!(ids(&state, "source"), ["source-record"]);
        assert_eq!(ids(&state, "destination"), ["keep-record"]);
        let before = tree_bytes(tmp.path());
        let (status, body) = copy(
            state.clone(),
            "source",
            "destination",
            Some(required),
            Some(vec!["settings"]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["status"], 400);
        assert!(body.get("taskID").is_none());
        assert!(body["message"].as_str().unwrap().contains("unscoped copy"));
        assert!(tree_bytes(tmp.path()) == before);
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_source_rechecks_deletion_while_copy_waits_at_destination_fence() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let (source, destination) = ("z-source", "a-destination");
    populated(&state, source, &["source-1", "source-2"]).await;
    populated(&state, destination, &["old"]).await;
    let before = tree_bytes(&tmp.path().join(destination));
    let hold = state
        .manager
        .guard_index_epoch(
            destination,
            state.manager.observe_index_epoch(destination).unwrap(),
        )
        .unwrap();
    let task = spawn_copy(state.clone(), source, destination);
    reaches_fence(tmp.path(), destination, &task).await;
    state
        .manager
        .delete_tenant(&source.to_owned())
        .await
        .unwrap();
    drop(hold);
    let (status, body) = timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(tree_bytes(&tmp.path().join(destination)) == before);
    assert_eq!(ids(&state, destination), ["old"]);
    published(&state, &body, false);
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_source_copy_fences_deletion_until_the_whole_source_is_published() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let (source, destination) = ("a-source", "z-destination");
    populated(&state, source, &["source-1", "source-2"]).await;
    populated(&state, destination, &["old"]).await;
    let hold = state
        .manager
        .guard_index_epoch(
            destination,
            state.manager.observe_index_epoch(destination).unwrap(),
        )
        .unwrap();
    let task = spawn_copy(state.clone(), source, destination);
    reaches_fence(tmp.path(), destination, &task).await;
    assert!(publication_admission_is_fenced(
        tmp.path(),
        &PublicationTarget::new(source).unwrap()
    ));
    let manager = state.manager.clone();
    let mut deletion = tokio::spawn(async move { manager.delete_tenant(&source.to_owned()).await });
    assert!(timeout(Duration::from_millis(50), &mut deletion)
        .await
        .is_err());
    drop(hold);
    let (status, body) = timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), deletion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ids(&state, destination), ["source-1", "source-2"]);
    assert!(
        !tmp.path().join(source).exists(),
        "copy logging must not recreate a deleted source"
    );
    assert_eq!(status, StatusCode::OK, "copy/delete race: {body}");
    published(&state, &body, true);
    state.manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_source_fences_and_rechecks_a_source_created_after_the_first_look() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let (source, destination) = ("z-source", "a-destination");
    populated(&state, destination, &["old"]).await;
    let hold = state
        .manager
        .guard_index_epoch(
            destination,
            state.manager.observe_index_epoch(destination).unwrap(),
        )
        .unwrap();
    let task = spawn_copy(state.clone(), source, destination);
    reaches_fence(tmp.path(), destination, &task).await;
    populated(&state, source, &["source-1", "source-2"]).await;
    let source_hold = state
        .manager
        .guard_index_epoch(source, state.manager.observe_index_epoch(source).unwrap())
        .unwrap();
    drop(hold);
    reaches_fence(tmp.path(), source, &task).await;
    assert!(
        !task.is_finished(),
        "even an initially absent source must be fenced"
    );
    drop(source_hold);
    let (status, body) = timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&state, destination), ["source-1", "source-2"]);
    published(&state, &body, true);
    state.manager.graceful_shutdown().await;
}

#[path = "copy_require_source_followup_tests.rs"]
pub(super) mod followup;
