//! A restored retry must return a task that the stock client's poll can read.
use super::*;
use flapjack::index::ha_log::{log_key, sha256, Cursor, LogObject, SnapshotMetrics};
use flapjack::index::oplog::OpLogEntry;

struct Saved {
    rows: Vec<OpLogEntry>,
    first: usize,
    answer: (StatusCode, Value),
    body: Value,
}

fn protection(enabled: bool) -> EnvVarRestoreGuard {
    if enabled {
        EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1")
    } else {
        EnvVarRestoreGuard::remove("FLAPJACK_HA_RETRY_RESULTS")
    }
}

async fn saved(protected: bool) -> Saved {
    let server = crate::ha_log::snapshot_capture_tests::store().await;
    let _env = environment(&server.uri());
    let _on = protection(protected);
    let root = tempfile::tempdir().unwrap();
    let n = node(&root, "split-task-source").await;
    promote(&n, 1).await;
    let body = json!({"requests":[
        {"action":"partialUpdateObject","body":{"objectID":"a","count":{"_operation":"Increment","value":1}}},
        {"action":"partialUpdateObject","body":{"objectID":"b","count":{"_operation":"Increment","value":1}}}
    ]});
    let answer = call(&n, BATCH, Some("split-poll"), body.clone()).await;
    assert_eq!(answer.0, StatusCode::OK);
    let number = answer.1["taskID"].as_i64().unwrap();
    let rows = n
        .state
        .manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .read_since(0)
        .unwrap();
    let first = rows
        .iter()
        .position(|row| {
            flapjack::index::ha_log::task_numbers::TaskFrame::read(&row.payload)
                .unwrap()
                .is_some_and(|frame| frame.number == number)
        })
        .unwrap();
    assert_eq!(rows.len() - first, 2, "one two-row counter save");
    n.state.manager.graceful_shutdown().await;
    Saved {
        rows,
        first,
        answer,
        body,
    }
}

async fn push(config: &HaLogConfig, cursor: &mut Cursor, entries: Vec<OpLogEntry>) {
    let object = LogObject {
        format: 1,
        record_type: if cursor.slot == 0 {
            "takeover"
        } else {
            "batch"
        }
        .into(),
        index_identity: "retry-docs".into(),
        tenant_id: "docs".into(),
        slot: cursor.slot + 1,
        batch_id: format!("split-poll-{}", cursor.slot),
        digest: sha256(&serde_json::to_vec(&entries).unwrap()),
        promotion_number: 1,
        writer_id: "split-poll-writer".into(),
        previous_hash: cursor.hash.clone(),
        entries,
    };
    let bytes = serde_json::to_vec(&object).unwrap();
    config
        .create(&log_key("retry-docs", object.slot), &bytes)
        .await
        .unwrap();
    *cursor = LogObject::decode_stored_after(&bytes, "docs", "retry-docs", cursor)
        .unwrap()
        .1;
}

async fn poll(n: &Node, number: i64) -> (StatusCode, Value) {
    raw_method(
        n,
        Method::GET,
        &format!("/1/indexes/docs/task/{number}"),
        None,
        Value::Null,
    )
    .await
}

fn split_ids(save: &Saved) -> [String; 2] {
    [save.first, save.first + 1].map(|at| {
        save.rows[at].payload["objectID"]
            .as_str()
            .unwrap()
            .to_owned()
    })
}

fn counters(n: &Node, ids: &[String; 2]) -> [Value; 2] {
    ids.each_ref().map(|id| {
        n.state
            .manager
            .get_document("docs", id)
            .unwrap()
            .unwrap()
            .to_json()["count"]
            .clone()
    })
}

#[derive(Clone, Copy)]
enum Proof {
    Valid,
    Missing,
    Expired,
    OffHistory,
    OffNever,
}

async fn checkpoint(save: &Saved) -> tempfile::TempDir {
    let follower = tempfile::tempdir().unwrap();
    let n = node(&follower, "split-task-follower").await;
    let [first, second] = split_ids(save);
    assert_ne!(
        first, second,
        "fixture needs two distinct canonical records"
    );
    assert_eq!(
        n.state
            .manager
            .get_document("docs", &first)
            .unwrap()
            .unwrap()
            .to_json()["count"],
        1,
        "the first canonical row must already be applied"
    );
    assert!(
        n.state
            .manager
            .get_document("docs", &second)
            .unwrap()
            .is_none(),
        "the second canonical row must not be applied before its upload"
    );
    let manager = &n.state.manager;
    let log = manager.ha_log().unwrap();
    let capture = log
        .capture_snapshot_context(
            manager,
            &log.index_context("docs").unwrap(),
            &mut SnapshotMetrics::default(),
        )
        .await
        .unwrap();
    assert_eq!(capture.contents_seq, save.rows[save.first].seq);
    let archive = capture.stage.archive().unwrap();
    drop(capture.guard);
    let restored = tempfile::tempdir().unwrap();
    let path = restored.path().join("docs");
    flapjack::index::snapshot::import_ha_from_file(archive.path(), &path).unwrap();
    let retained = flapjack::index::oplog::OpLog::open(&path.join("oplog"), "docs", "inspect")
        .unwrap()
        .read_since(0)
        .unwrap();
    assert!(
        retained.iter().all(|row| row.seq > capture.contents_seq),
        "snapshot must really retire the task's first row"
    );
    n.state.manager.graceful_shutdown().await;
    restored
}

fn prepare_proof(path: &std::path::Path, proof: Proof) {
    let file = path.join("ha-retry-results.json");
    match proof {
        Proof::Missing => std::fs::remove_file(&file).unwrap(),
        Proof::Expired => {
            let mut ledger: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let expiry = flapjack::index::ha_log::task_numbers::retry_results::now_ms() - 1;
            ledger["frame_prefix"]["started"] = json!(expiry - 600_000);
            ledger["frame_prefix"]["expires"] = json!(expiry);
            std::fs::write(&file, serde_json::to_vec(&ledger).unwrap()).unwrap();
        }
        Proof::OffHistory => assert!(
            file.is_file(),
            "OFF restart must encounter old valid history"
        ),
        Proof::OffNever => assert!(!file.exists(), "never-ON snapshot must not invent history"),
        Proof::Valid => {}
    }
}

async fn verify_restored(restored: &tempfile::TempDir, save: Saved, proof: Proof) {
    let ids = split_ids(&save);
    let n = node(restored, "split-task-restored").await;
    promote(&n, 2).await;
    let number = save.answer.1["taskID"].as_i64().unwrap();
    if matches!(proof, Proof::Valid) {
        assert_eq!(
            raw_call(&n, BATCH, Some("split-poll"), save.body).await,
            save.answer,
            "retry must retain the acknowledged task number and reply"
        );
    }
    let task = poll(&n, number).await;
    let expected = if matches!(proof, Proof::Valid) {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    assert_eq!(
        task.0, expected,
        "restored retry task must be publicly pollable: {task:?}"
    );
    if matches!(proof, Proof::Valid) {
        assert_eq!(task.1["status"], "published");
    }
    assert_eq!(counters(&n, &ids), [json!(1), json!(1)]);
    n.state.manager.graceful_shutdown().await;
    drop(n);
    let n = node(restored, "split-task-restored").await;
    let cold = poll(&n, number).await;
    assert_eq!(
        cold.0, expected,
        "task certificate must survive a second restart"
    );
    if matches!(proof, Proof::Valid) {
        assert_eq!(cold.1["status"], "published");
    }
    assert_eq!(counters(&n, &ids), [json!(1), json!(1)]);
    n.state.manager.graceful_shutdown().await;
}

async fn restored_task(proof: Proof) {
    let protected = !matches!(proof, Proof::OffNever);
    let save = saved(protected).await;
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let _env = environment(&store.uri());
    let _on = protection(protected);
    let uploads = tempfile::tempdir().unwrap();
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.prepare_registrations(uploads.path()).unwrap();
    let mut cursor = Cursor::default();
    push(&config, &mut cursor, vec![]).await;
    if save.first > 0 {
        push(&config, &mut cursor, save.rows[..save.first].to_vec()).await;
    }
    push(&config, &mut cursor, vec![save.rows[save.first].clone()]).await;
    let restored = checkpoint(&save).await;
    prepare_proof(&restored.path().join("docs"), proof);
    // Change only the process mode: the real checkpoint and canonical suffix
    // remain untouched, so OFF must give base's unknown-task answer.
    let _recovery = protection(!matches!(proof, Proof::OffHistory | Proof::OffNever));
    push(&config, &mut cursor, save.rows[save.first + 1..].to_vec()).await;
    verify_restored(&restored, save, proof).await;
}

fn run(proof: Proof) {
    let _env = ENV_MUTEX.lock().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(restored_task(proof));
}

#[test]
#[serial_test::serial]
fn restored_split_retry_task_is_publicly_pollable() {
    run(Proof::Valid);
}

#[test]
#[serial_test::serial]
fn restored_split_missing_frame_never_publishes_a_task() {
    run(Proof::Missing);
}

#[test]
#[serial_test::serial]
fn restored_split_expired_frame_never_publishes_a_task() {
    run(Proof::Expired);
}

#[test]
#[serial_test::serial]
fn restored_split_off_old_history_keeps_base_task_answer() {
    run(Proof::OffHistory);
}

#[test]
#[serial_test::serial]
fn restored_split_never_on_keeps_base_task_answer() {
    run(Proof::OffNever);
}
