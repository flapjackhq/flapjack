//! A live receipt survives the real 200,000-task snapshot boundary.
use super::*;
use flapjack::index::ha_log::{log_key, sha256, Cursor, LogObject, SnapshotMetrics};
use flapjack::index::oplog::OpLogEntry;
use flapjack::index::version_store::{ClientTaskRead, VersionStore};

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
        batch_id: format!("retention-{}", cursor.slot),
        digest: sha256(&serde_json::to_vec(&entries).unwrap()),
        promotion_number: 1,
        writer_id: "retention-writer".into(),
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

struct SavedFixture {
    archive: tempfile::NamedTempFile,
    _root: tempfile::TempDir,
    _store: wiremock::MockServer,
    _env: Vec<EnvVarRestoreGuard>,
    answer: (StatusCode, Value),
}
async fn fixture() -> SavedFixture {
    let source_store = crate::ha_log::snapshot_capture_tests::store().await;
    let source_env = environment(&source_store.uri());
    let _on = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let root = tempfile::tempdir().unwrap();
    let source = node(&root, "retention-source").await;
    promote(&source, 1).await;
    assert_eq!(
        call(
            &source,
            BATCH,
            None,
            json!({"requests":[{"action":"addObject","body":{"objectID":"counter","count":0}}]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let saved = patch(&source, "retained-task").await;
    assert_eq!(saved.0, StatusCode::OK);
    let number = saved.1["taskID"].as_i64().unwrap();
    let rows = source
        .state
        .manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .read_since(0)
        .unwrap();
    source.state.manager.graceful_shutdown().await;
    drop(source);
    drop(source_env);
    drop(source_store);
    let store = crate::ha_log::snapshot_capture_tests::store().await;
    let env = environment(&store.uri());
    std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
    let registrations = tempfile::tempdir().unwrap();
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.prepare_registrations(registrations.path()).unwrap();
    let mut cursor = Cursor::default();
    push(&config, &mut cursor, vec![]).await;
    push(&config, &mut cursor, rows).await;
    // These are 200,000 later, complete ordinary canonical delete saves, each
    // with its own task number/position and no retry metadata. Replay uses the
    // native task-table writer, not inserted SQL or fabricated export rows.
    for start in (0..200_000).step_by(1_000) {
        let rows = (start..start + 1_000)
            .enumerate()
            .map(|(offset, ordinal)| {
                let mut payload = json!({"objectID":format!("ordinary-{ordinal}")});
                flapjack::index::ha_log::task_numbers::TaskFrame {
                    number: number + ordinal as i64 + 1,
                    ordinal: 0,
                    total: 1,
                    eligible: true,
                }
                .insert(&mut payload)
                .unwrap();
                OpLogEntry {
                    seq: cursor.source_seq + offset as u64 + 1,
                    timestamp_ms: flapjack::index::ha_log::task_numbers::retry_results::now_ms(),
                    node_id: "ordinary-writer".into(),
                    tenant_id: "docs".into(),
                    op_type: "delete".into(),
                    payload,
                }
            })
            .collect();
        push(&config, &mut cursor, rows).await;
    }
    let follower_root = tempfile::tempdir().unwrap();
    let follower = node(&follower_root, "retention-follower").await;
    assert_eq!(count(&follower), 1);
    let log = follower.state.manager.ha_log().unwrap();
    let captured = log
        .capture_snapshot_context(
            &follower.state.manager,
            &log.index_context("docs").unwrap(),
            &mut SnapshotMetrics::default(),
        )
        .await
        .unwrap();
    let tasks: Value = serde_json::from_slice(
        &std::fs::read(captured.stage.path().join("ha-client-tasks.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(tasks["tasks"].as_array().unwrap().len(), 200_000);
    assert!(
        !tasks["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["number"] == number),
        "real bounded export retained the old task unexpectedly"
    );
    let archive = captured.stage.archive().unwrap();
    drop(captured.guard);
    follower.state.manager.graceful_shutdown().await;
    SavedFixture {
        archive,
        _root: follower_root,
        _store: store,
        _env: env,
        answer: saved,
    }
}

async fn retained_task(on: bool) {
    let saved_fixture = fixture().await;
    let archive = &saved_fixture.archive;
    let saved = saved_fixture.answer.clone();
    let _mode = if on {
        EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1")
    } else {
        EnvVarRestoreGuard::remove("FLAPJACK_HA_RETRY_RESULTS")
    };
    let restored = tempfile::tempdir().unwrap();
    let path = restored.path().join("docs");
    flapjack::index::snapshot::import_ha_from_file(archive.path(), &path).unwrap();
    let number = saved.1["taskID"].as_i64().unwrap();
    assert_eq!(
        VersionStore::read_client_task(&path, number),
        ClientTaskRead::Unknown
    );
    let n = node(&restored, "retention-restored").await;
    promote(&n, 2).await;
    let reply = raw_call(&n, PATCH, Some("retained-task"), increment()).await;
    assert_eq!(reply.0, StatusCode::OK);
    if on {
        assert_eq!(reply, saved, "live receipt must keep its original reply");
        let poll = raw_method(
            &n,
            Method::GET,
            &format!("/1/indexes/docs/task/{number}"),
            None,
            Value::Null,
        )
        .await;
        assert_eq!(
            poll.0,
            StatusCode::OK,
            "retry returned a live receipt whose task was not repaired: {poll:?}"
        );
        assert_eq!(poll.1["status"], "published");
        assert_eq!(count(&n), 1);
    } else {
        assert_ne!(reply.1["taskID"], saved.1["taskID"]);
        assert_eq!(count(&n), 2, "OFF must perform main's ordinary save");
        assert_eq!(
            VersionStore::read_client_task(&path, number),
            ClientTaskRead::Unknown
        );
        assert_eq!(
            raw_method(
                &n,
                Method::GET,
                &format!("/1/indexes/docs/task/{number}"),
                None,
                Value::Null
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    n.state.manager.graceful_shutdown().await;
    drop(n);
    cold_task(&restored, number, on).await;
}

async fn cold_task(restored: &tempfile::TempDir, number: i64, on: bool) {
    let n = node(restored, "retention-restored").await;
    let cold = raw_method(
        &n,
        Method::GET,
        &format!("/1/indexes/docs/task/{number}"),
        None,
        Value::Null,
    )
    .await;
    assert_eq!(
        cold.0,
        if on {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        }
    );
    if on {
        assert_eq!(cold.1["status"], "published");
    }
    assert_eq!(count(&n), if on { 1 } else { 2 });
    n.state.manager.graceful_shutdown().await;
}

fn run(on: bool) {
    let _env = ENV_MUTEX.lock().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(retained_task(on));
}
#[test]
#[serial_test::serial]
fn live_retry_receipt_repairs_task_after_bounded_snapshot() {
    run(true);
}
#[test]
#[serial_test::serial]
fn off_receipt_keeps_base_after_bounded_snapshot() {
    run(false);
}
