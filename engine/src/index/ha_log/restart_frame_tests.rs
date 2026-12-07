//! Activation must reconstruct complete tasks above the pre-recovery bound.
use super::*;
use crate::index::oplog::{OpLogOperation, OpLogOrigin};
use crate::types::TaskStatus;
use serde_json::json;
use wiremock::MockServer;

const FIRST: i64 = 7_000_000_000_100;

fn rows() -> Vec<OpLogEntry> {
    [(FIRST, 0, 4, true), (FIRST, 1, 4, true),
     (FIRST, 2, 4, true), (FIRST, 3, 4, true),
     (FIRST + 1, 0, 1, true), (FIRST + 2, 0, 1, false),
     (FIRST + 3, 0, 2, true), (FIRST + 4, 1, 2, true),
     (FIRST + 5, 0, 1, true)]
        .into_iter()
        .enumerate()
        .map(|(offset, (number, ordinal, total, eligible))| {
            let seq = offset as u64 + 1;
            let mut payload = json!({"objectID":seq.to_string(),"body":{"objectID":seq.to_string(),"marker":"recovered"}});
            task_numbers::TaskFrame { number, ordinal, total, eligible }.insert(&mut payload).unwrap();
            if offset < 4 {
                // The complete four-row task crosses the 8 MiB bounded-read
                // boundary; activation must retain its frame progress.
                payload["body"]["padding"] = json!("x".repeat(2_150_000));
            }
            OpLogEntry {seq, timestamp_ms:100 + seq, node_id:"fixture-writer".into(), tenant_id:"docs".into(), op_type:"upsert".into(), payload}
        })
        .collect()
}

async fn restart_image(
    committed: usize,
    confirmed: usize,
) -> (tempfile::TempDir, MockServer, HaLogConfig) {
    let server = MockServer::start().await;
    super::tests::mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let source = rows();
    if committed != 0 {
        manager
            .replay_ha_entries("docs", &source[..committed])
            .await
            .unwrap();
    }
    let oplog = manager.get_or_create_oplog_result("docs").unwrap();
    manager.graceful_shutdown().await;
    oplog
        .append_operations_for_task(
            "synthetic-unacknowledged-tail",
            source[committed..]
                .iter()
                .map(|row| {
                    OpLogOperation::replicated(
                        &row.op_type,
                        row.payload.clone(),
                        OpLogOrigin::new(row.timestamp_ms, &row.node_id).with_origin_seq(row.seq),
                    )
                })
                .collect(),
        )
        .unwrap();
    assert_eq!(oplog.current_seq(), 9);
    assert_eq!(
        oplog.committed_seq().unwrap().unwrap_or(0),
        committed as u64
    );
    let canonical = oplog.read_since(0).unwrap();
    drop(oplog);
    drop(manager);

    // This crash image models the future write-ahead order without claiming a
    // successful live ACK: no engine request here acknowledges an unapplied row.
    let mut config = super::tests::config(&server.uri());
    config.pipeline = true;
    config.io_timeout = Duration::from_secs(5);
    config.ack_timeout = Duration::from_secs(10);
    let mut journal = Journal::fresh("unique-docs", "");
    let mut takeover = LogObject::new(
        "docs",
        "unique-docs",
        &Cursor::default(),
        vec![],
        "fixture-writer",
        1,
    )
    .unwrap();
    takeover.record_type = "takeover".into();
    let bytes = serde_json::to_vec(&takeover).unwrap();
    config
        .create(&log_key("unique-docs", 1), &bytes)
        .await
        .unwrap();
    let (_, mut cursor) =
        LogObject::decode_stored_after(&bytes, "docs", "unique-docs", &Cursor::default()).unwrap();
    let mut leadership = Leadership::default().after(&takeover).unwrap();
    for row in canonical {
        let object = LogObject::new(
            "docs",
            "unique-docs",
            &cursor,
            vec![row],
            "fixture-writer",
            1,
        )
        .unwrap();
        let bytes = serde_json::to_vec(&object).unwrap();
        config
            .create(&log_key("unique-docs", object.slot), &bytes)
            .await
            .unwrap();
        let (_, next) =
            LogObject::decode_stored_after(&bytes, "docs", "unique-docs", &cursor).unwrap();
        cursor = next;
        leadership = leadership.after(&object).unwrap();
        if cursor.source_seq == confirmed as u64 {
            journal.cursor = cursor.clone();
            journal.leadership = leadership.clone();
        }
    }
    assert_eq!(journal.cursor.source_seq, confirmed as u64);
    journal.max_task_number = FIRST + 5;
    journal
        .save(&root.path().join("docs").join(STATE_FILE))
        .unwrap();
    (root, server, config)
}

async fn check_restart(committed: usize, confirmed: usize) {
    let _credentials = super::tests::Credentials::local();
    let (root, _server, config) = restart_image(committed, confirmed).await;
    let manager = IndexManager::new(root.path());
    let activation =
        tokio::time::timeout(Duration::from_secs(30), manager.enable_ha_log(config)).await;
    assert!(
        matches!(activation, Ok(Ok(()))),
        "activation: {activation:?}"
    );
    let log = manager.ha_log().unwrap();
    let tasks = [FIRST, FIRST + 1, FIRST + 5]
        .map(|number| manager.ha_client_task(Some("docs"), &number.to_string()));
    let excluded = [FIRST + 2, FIRST + 3, FIRST + 4].map(|number| {
        manager
            .ha_client_task(Some("docs"), &number.to_string())
            .is_err()
    });
    let published = tasks
        .iter()
        .map(|task| task.as_ref().map(|task| log.task_published(task).unwrap()))
        .collect::<Vec<_>>();
    let count = manager
        .get_or_load("docs")
        .unwrap()
        .reader()
        .searcher()
        .num_docs();
    let final_seq = manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .committed_seq()
        .unwrap();
    let applied = log
        .index_context("docs")
        .unwrap()
        .upload
        .applied
        .load(Ordering::Acquire);
    manager.graceful_shutdown().await;
    let bound = (committed as u64).min(confirmed as u64);
    for (offset, task) in tasks.iter().enumerate() {
        if offset == 0 && bound >= 4 {
            assert!(
                task.is_err(),
                "frame at or below the registration bound was resurrected"
            );
        } else {
            assert!(
                task.is_ok(),
                "complete task above pre-recovery bound {bound} missing: {task:?}"
            );
            assert_eq!(task.as_ref().unwrap().status, TaskStatus::Succeeded);
            assert_eq!(published[offset].as_ref().unwrap(), &true);
        }
    }
    assert!(
        excluded.into_iter().all(|missing| missing),
        "ineligible or incomplete frame published"
    );
    assert_eq!(count, 9);
    assert_eq!(final_seq, Some(9));
    assert_eq!(
        applied, 9,
        "activation did not publish the recovered apply watermark"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_restart_registers_confirmed_but_unapplied_complete_frames() {
    check_restart(0, 9).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_restart_skips_frames_at_the_pre_recovery_bound() {
    check_restart(4, 9).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_restart_catches_up_when_cursor_is_behind_committed() {
    check_restart(9, 4).await;
}

#[tokio::test]
#[serial_test::serial]
async fn pipeline6_recovery_never_certifies_a_partial_frame_before_a_later_poison() {
    let _credentials = super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let mut entries = rows();
    entries.truncate(4);
    entries.push(OpLogEntry {
        seq: 5,
        timestamp_ms: 105,
        node_id: "fixture-writer".into(),
        tenant_id: "docs".into(),
        op_type: "upsert".into(),
        payload: json!({"objectID":"later-poison","body":42}),
    });
    manager
        .get_or_create_oplog_result("docs")
        .unwrap()
        .append_operations_for_task(
            "synthetic-no-ack",
            entries
                .into_iter()
                .map(|row| {
                    OpLogOperation::replicated(
                        row.op_type,
                        row.payload,
                        OpLogOrigin::new(row.timestamp_ms, row.node_id).with_origin_seq(row.seq),
                    )
                })
                .collect(),
        )
        .unwrap();
    manager.graceful_shutdown().await;
    drop(manager);
    Journal::fresh("unique-docs", "")
        .save(&path.join(STATE_FILE))
        .unwrap();

    let manager = IndexManager::new(root.path());
    let mut config = super::tests::config("http://127.0.0.1:9");
    // Install the existing bounded recovery mode without activating a remote
    // namespace. All rows are synthetic, and none received an engine HTTP200.
    config.identities.clear();
    manager.enable_ha_log(config).await.unwrap();
    let result = manager.get_or_load("docs");
    let committed = manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .committed_seq()
        .unwrap()
        .unwrap_or(0);
    manager.graceful_shutdown().await;
    assert!(
        result.is_err(),
        "the deliberately poisoned next task must refuse recovery"
    );
    assert_eq!(
        committed, 4,
        "the successful recovery window certified only part of its four-row task"
    );
}

/// The byte target falls after P0/4; extending through P1/4 must stop at G,
/// not mistake a legal torn unacknowledged P followed by G for log corruption.
#[tokio::test]
#[serial_test::serial]
async fn pipeline6_review_torn_frame_followed_by_complete_frame_reopens() {
    let _credentials = super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let frames = [
        (FIRST, 0, 2),
        (FIRST, 1, 2),
        (FIRST + 1, 0, 4),
        (FIRST + 1, 1, 4),
        (FIRST + 2, 0, 1),
    ];
    let operations = frames
        .into_iter()
        .enumerate()
        .map(|(offset, (number, ordinal, total))| {
            let id = offset.to_string();
            let mut payload = json!({"objectID":id,"body":{"objectID":id}});
            if offset < 4 {
                payload["body"]["padding"] = json!("x".repeat(2_500_000));
            }
            task_numbers::TaskFrame {
                number,
                ordinal,
                total,
                eligible: true,
            }
            .insert(&mut payload)
            .unwrap();
            OpLogOperation::replicated(
                "upsert",
                payload,
                OpLogOrigin::new(100 + offset as u64, "fixture-writer")
                    .with_origin_seq(offset as u64 + 1),
            )
        })
        .collect();
    let oplog = manager.get_or_create_oplog_result("docs").unwrap();
    oplog
        .append_operations_for_task("synthetic-torn-tail-no-ack", operations)
        .unwrap();
    assert_eq!(
        oplog
            .read_recovery_bounded(0, MAX_ENTRIES_BYTES)
            .unwrap()
            .len(),
        3,
        "fixture must end the initial window at P0/4"
    );
    manager.graceful_shutdown().await;
    drop(oplog);
    drop(manager);
    Journal::fresh("unique-docs", "")
        .save(&path.join(STATE_FILE))
        .unwrap();
    let manager = IndexManager::new(root.path());
    let mut cfg = super::tests::config("http://127.0.0.1:9");
    cfg.identities.clear();
    manager.enable_ha_log(cfg).await.unwrap();
    let result = manager.get_or_load("docs");
    let count = result
        .as_ref()
        .ok()
        .map(|index| index.reader().searcher().num_docs());
    let partial = crate::index::version_store::VersionStore::read_client_task(&path, FIRST + 1);
    let complete = crate::index::version_store::VersionStore::read_client_task(&path, FIRST + 2);
    manager.graceful_shutdown().await;
    assert!(result.is_ok(), "legal torn frame prevented reopening");
    assert_eq!(count, Some(5));
    assert_eq!(
        partial,
        crate::index::version_store::ClientTaskRead::Unknown
    );
    assert_eq!(
        complete,
        crate::index::version_store::ClientTaskRead::Published(5)
    );
}
