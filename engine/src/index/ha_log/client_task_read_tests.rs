//! HA task reads once memory no longer holds the task: rows recorded at native APPLY completion, both coverage frontiers, and the no-row rule.
use super::*;
use crate::index::ha_log::tests::{config, mock_persistent_log, Credentials};
use crate::types::Document;
use wiremock::MockServer;

async fn ha_engine(
    root: &Path,
    server: &MockServer,
    writer_term: Option<u64>,
) -> Arc<IndexManager> {
    ha_engine_polling(root, server, writer_term, Duration::from_secs(2)).await
}

/// `poll_interval` is how often an idle engine reads the log on its own.
async fn ha_engine_polling(
    root: &Path,
    server: &MockServer,
    writer_term: Option<u64>,
    poll_interval: Duration,
) -> Arc<IndexManager> {
    let manager = IndexManager::new(root);
    if !root.join("docs").exists() {
        manager.create_tenant("docs").unwrap();
    }
    let mut cfg = config(&server.uri());
    cfg.io_timeout = Duration::from_secs(2);
    cfg.ack_timeout = Duration::from_secs(5);
    cfg.poll_interval = poll_interval;
    cfg.pipeline = pipeline_from_env().unwrap();
    manager.enable_ha_log(cfg).await.unwrap();
    if let Some(term) = writer_term {
        assert!(manager
            .ha_log()
            .unwrap()
            .promote(&manager, "docs", term)
            .await
            .unwrap());
    }
    manager
}

/// A write the HA log acknowledged (its rows confirmed remotely), as the
/// finished task memory holds it.
async fn acknowledged_write(manager: &IndexManager, id: &str) -> crate::types::TaskInfo {
    let admitted = manager
        .add_documents_durable(
            "docs",
            vec![
                Document::from_json(&serde_json::json!({"objectID": id, "marker": "acked"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    manager
        .ha_log()
        .unwrap()
        .confirm_task(manager, &admitted.id)
        .await
        .unwrap();
    // These tests deliberately inspect the finished task's persisted history.
    // S3 acknowledgment alone no longer establishes that fixture boundary.
    assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
    manager.get_task(&admitted.id).unwrap()
}

async fn read(manager: &IndexManager, number: i64) -> HaTaskRead {
    manager
        .ha_log()
        .unwrap()
        .client_task_after_restart(manager, "docs", &number.to_string())
        .await
}

/// Design: "HA write, restart the writer, waitForTask resolves". The writer
/// records the row when native APPLY finishes its frame; a restarted writer has
/// no task in memory and answers from the row, at the task's source sequence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_ha_writer_restart_reads_its_acknowledged_task_published() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    let task = acknowledged_write(&writer, "before-restart").await;
    let source_seq = task.ha_source_seq().unwrap();
    writer.graceful_shutdown().await;
    drop(writer);

    let restarted = ha_engine(root.path(), &server, None).await;
    assert!(
        restarted
            .ha_client_task(Some("docs"), &task.numeric_id.to_string())
            .is_err(),
        "fixture: memory must not hold the task after the restart"
    );
    let started = std::time::Instant::now();
    let answer = read(&restarted, task.numeric_id).await;
    println!(
        "HA_TASK_READ_PUBLISHED_MS={}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(answer, HaTaskRead::Published(source_seq));
    restarted.graceful_shutdown().await;
}

/// Design: "HA write, fail over, waitForTask resolves on the new writer". A
/// follower applying the log object records the row; promoted, it answers
/// for the earlier writer's task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_ha_failover_reads_the_earlier_writers_task_published_on_the_new_writer()
{
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let first_root = tempfile::tempdir().unwrap();
    let first = ha_engine(first_root.path(), &server, Some(1)).await;
    let task = acknowledged_write(&first, "before-failover").await;
    let source_seq = task.ha_source_seq().unwrap();
    first.graceful_shutdown().await;
    drop(first);

    let next_root = tempfile::tempdir().unwrap();
    let next = ha_engine(next_root.path(), &server, Some(2)).await;
    assert_eq!(
        read(&next, task.numeric_id).await,
        HaTaskRead::Published(source_seq)
    );
    next.graceful_shutdown().await;
}

/// A row counts only when this engine's confirmed position covers it: a
/// commit made before the HA log was enabled can leave rows that nothing
/// confirmed (and an ordinary row with no oplog row has sequence 0).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_ha_row_beyond_the_confirmed_position_reads_not_published() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    acknowledged_write(&writer, "confirmed").await;
    let confirmed = writer
        .ha_log()
        .unwrap()
        .confirmed_source_seq("docs")
        .unwrap();
    let ahead = chrono::Utc::now().timestamp_millis() + 1_000_000_000;
    crate::index::version_store::VersionStore::record_client_tasks(
        &root.path().join("docs"),
        &[
            crate::index::version_store::ClientTaskRow {
                number: ahead,
                last_seq: confirmed + 5,
            },
            crate::index::version_store::ClientTaskRow {
                number: ahead + 1,
                last_seq: 0,
            },
        ],
    )
    .unwrap();
    assert_eq!(read(&writer, ahead).await, HaTaskRead::NotPublished);
    assert_eq!(read(&writer, ahead + 1).await, HaTaskRead::NotPublished);
    writer.graceful_shutdown().await;
}

/// No row on the admitted writer: 404, but only after the forced log-end
/// probe passes with admission still passing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_ha_writer_reads_a_never_issued_id_unknown_after_its_log_end_probe() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    acknowledged_write(&writer, "seed").await;
    let started = std::time::Instant::now();
    let answer = read(&writer, 9_999_999_999_999).await;
    let elapsed = started.elapsed();
    println!("HA_TASK_READ_UNKNOWN_MS={}", elapsed.as_secs_f64() * 1000.0);
    assert_eq!(answer, HaTaskRead::Unknown);
    // The probe is bounded at 500 ms; the margin is for a loaded host.
    assert!(elapsed < Duration::from_secs(2), "the 404 took {elapsed:?}");
    writer.graceful_shutdown().await;
}

/// Design: "old writer still up and idle, takeover confirmed elsewhere, a
/// write through the new writer: the old writer answers notPublished, never
/// 404". Its admission still passes until the probe finds the takeover.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_idle_old_writer_answers_not_published_for_the_new_writers_task() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let old_root = tempfile::tempdir().unwrap();
    // Idle: it never reads the log on its own during the test, so only the
    // read's forced probe can find the takeover.
    let old = ha_engine_polling(
        old_root.path(),
        &server,
        Some(1),
        Duration::from_secs(3_600),
    )
    .await;
    acknowledged_write(&old, "seed").await;

    let new_root = tempfile::tempdir().unwrap();
    let new = ha_engine(new_root.path(), &server, Some(2)).await;
    let task = acknowledged_write(&new, "through-new-writer").await;
    assert!(
        old.ha_log().unwrap().admit("docs").is_ok(),
        "fixture: the idle old writer must not know of the takeover yet"
    );
    assert_eq!(read(&old, task.numeric_id).await, HaTaskRead::NotPublished);
    assert_eq!(
        read(&new, task.numeric_id).await,
        HaTaskRead::Published(task.ha_source_seq().unwrap())
    );
    old.graceful_shutdown().await;
    new.graceful_shutdown().await;
}

/// A fabricated row covered remotely still cannot certify an unapplied view.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_confirmed_without_applied_is_not_published() {
    let _credentials = Credentials::local();
    let _pipeline = super::super::pipeline_tests::PipelineOn::new();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    acknowledged_write(&writer, "seed").await;
    let log = writer.ha_log().unwrap();
    let upload = log.index_upload("docs").unwrap();
    let beyond_applied = upload.applied.load(Ordering::Acquire) + 1;
    let number = chrono::Utc::now().timestamp_millis() + 1_000_000_000;
    crate::index::version_store::VersionStore::record_client_tasks(
        &root.path().join("docs"),
        &[crate::index::version_store::ClientTaskRow {
            number,
            last_seq: beyond_applied,
        }],
    )
    .unwrap();
    upload.confirmed.store(beyond_applied, Ordering::Release);
    assert_eq!(read(&writer, number).await, HaTaskRead::NotPublished);
    writer.graceful_shutdown().await;
}

/// A table read started on a retired registration cannot borrow the replacement's
/// frontiers, even when it happens to have the same source sequence coordinates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_pending_read_cannot_bind_to_a_replacement_generation() {
    let _credentials = Credentials::local();
    let _pipeline = super::super::pipeline_tests::PipelineOn::new();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    acknowledged_write(&writer, "seed").await;
    let log = writer.ha_log().unwrap();
    let old = log.index_upload("docs").unwrap();
    let sequence = old.confirmed.load(Ordering::Acquire);
    let number = chrono::Utc::now().timestamp_millis() + 1_000_000_000;
    crate::index::version_store::VersionStore::record_client_tasks(
        &root.path().join("docs"),
        &[crate::index::version_store::ClientTaskRow {
            number,
            last_seq: sequence,
        }],
    )
    .unwrap();
    let id = number.to_string();
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    READ_AFTER_SQL.insert(root.path().join("docs"), (arrived.clone(), release.clone()));
    let mut pending = Box::pin(log.client_task_after_restart(&writer, "docs", &id));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = arrived.notified() => {},
            result = pending.as_mut() => panic!("read skipped its SQL handoff: {result:?}"),
        }
    })
    .await
    .expect("read did not finish its SQL lookup");
    let replacement = Arc::new(IndexUpload::new(
        &log.config,
        old.registration.read().unwrap().clone(),
        uuid::Uuid::new_v4(),
    ));
    replacement.confirmed.store(sequence, Ordering::Release);
    replacement.applied.store(sequence, Ordering::Release);
    replacement.ready.store(true, Ordering::Release);
    replacement.writable.store(true, Ordering::Release);
    log.indexes
        .write()
        .unwrap()
        .insert("docs".into(), replacement);
    release.notify_one();
    assert_eq!(pending.await, HaTaskRead::NotPublished);
    writer.graceful_shutdown().await;
}

/// APPLY may receive one original client frame through several replay commits;
/// the first commit must not create a publishable client task row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_history_only_the_final_frame_commit_records_the_task() {
    let _credentials = Credentials::local();
    let _pipeline = super::super::pipeline_tests::PipelineOn::new();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    acknowledged_write(&writer, "seed").await;
    let first = writer
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .current_seq()
        + 1;
    let number = chrono::Utc::now().timestamp_millis() + 1_000_000_000;
    let rows: Vec<_> = (0..2)
        .map(|ordinal| {
            let id = format!("frame-{ordinal}");
            let mut payload =
                serde_json::json!({"objectID":id,"body":{"objectID":id,"marker":"replayed"}});
            TaskFrame {
                number,
                ordinal,
                total: 2,
                eligible: true,
            }
            .insert(&mut payload)
            .unwrap();
            OpLogEntry {
                seq: first + ordinal as u64,
                timestamp_ms: 1,
                node_id: "source".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload,
            }
        })
        .collect();
    writer.replay_ha_entries("docs", &rows[..1]).await.unwrap();
    assert_eq!(
        crate::index::version_store::VersionStore::read_client_task(
            &root.path().join("docs"),
            number
        ),
        crate::index::version_store::ClientTaskRead::Unknown
    );
    writer.replay_ha_entries("docs", &rows[1..]).await.unwrap();
    assert_eq!(
        crate::index::version_store::VersionStore::read_client_task(
            &root.path().join("docs"),
            number
        ),
        crate::index::version_store::ClientTaskRead::Published(first + 1)
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while read(&writer, number).await != HaTaskRead::Published(first + 1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("complete native frame was not confirmed");
    assert!(writer.get_document("docs", "seed").unwrap().is_some());
    writer.graceful_shutdown().await;
}

/// Conditional-PUT confirmation must not synchronously visit the task database.
#[tokio::test]
#[serial_test::serial]
async fn pipeline6_history_confirmation_does_not_open_the_task_store() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let database = crate::index::version_store::VersionStore::database_path(&path);
    std::fs::create_dir_all(&database).unwrap(); // directory, so SQLite open fails
    let cfg = config(&server.uri());
    let upload = super::super::tests::pending_upload(&cfg);
    let mut journal = upload.journal.lock().await.clone();
    let pending = journal.pending.as_mut().unwrap();
    TaskFrame {
        number: 700_000_001,
        ordinal: 0,
        total: 1,
        eligible: true,
    }
    .insert(&mut pending.entries[0].payload)
    .unwrap();
    let wire = serde_json::to_vec(pending).unwrap();
    let cursor = Cursor {
        slot: pending.slot,
        hash: sha256(&wire),
        source_seq: pending.entries.last().unwrap().seq,
    };
    journal.pending_wire = Some(String::from_utf8(wire).unwrap());
    confirm_journal(
        &mut journal,
        cursor.clone(),
        &path.join(STATE_FILE),
        &upload,
    )
    .unwrap();
    assert_eq!(journal.cursor, cursor);
    assert_eq!(upload.confirmed.load(Ordering::Acquire), cursor.source_seq);
    assert_eq!(journal.max_task_number, 700_000_001);
    assert!(
        database.is_dir(),
        "confirmation changed the task-store path"
    );
}

/// A cold follower cannot rely on the old process's unfinished-frame cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_review_restarted_follower_certifies_the_final_row() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let cfg = config(&server.uri());
    let number = 7_000_000_001_001;
    let rows: Vec<_> = (0..3)
        .map(|ordinal| {
            let id = format!("split-{ordinal}");
            let mut payload = serde_json::json!({"objectID":id,"body":{"objectID":id}});
            TaskFrame {
                number,
                ordinal,
                total: 3,
                eligible: true,
            }
            .insert(&mut payload)
            .unwrap();
            OpLogEntry {
                seq: ordinal as u64 + 1,
                timestamp_ms: 1,
                node_id: "source".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload,
            }
        })
        .collect();
    let mut takeover = LogObject::new(
        "docs",
        "unique-docs",
        &Cursor::default(),
        vec![],
        "source",
        1,
    )
    .unwrap();
    takeover.record_type = "takeover".into();
    let wire = serde_json::to_vec(&takeover).unwrap();
    cfg.create(&log_key("unique-docs", 1), &wire).await.unwrap();
    let (_, cursor) =
        LogObject::decode_stored_after(&wire, "docs", "unique-docs", &Cursor::default()).unwrap();
    let prefix = LogObject::new(
        "docs",
        "unique-docs",
        &cursor,
        rows[..2].to_vec(),
        "source",
        1,
    )
    .unwrap();
    let wire = serde_json::to_vec(&prefix).unwrap();
    cfg.create(&log_key("unique-docs", 2), &wire).await.unwrap();
    let (_, cursor) =
        LogObject::decode_stored_after(&wire, "docs", "unique-docs", &cursor).unwrap();
    let root = tempfile::tempdir().unwrap();
    let follower = ha_engine(root.path(), &server, None).await;
    assert_eq!(
        follower
            .get_or_load("docs")
            .unwrap()
            .reader()
            .searcher()
            .num_docs(),
        2
    );
    assert_eq!(
        crate::index::version_store::VersionStore::read_client_task(
            &root.path().join("docs"),
            number
        ),
        crate::index::version_store::ClientTaskRead::Unknown
    );
    follower.graceful_shutdown().await;
    drop(follower);
    let suffix = LogObject::new(
        "docs",
        "unique-docs",
        &cursor,
        rows[2..].to_vec(),
        "source",
        1,
    )
    .unwrap();
    cfg.create(
        &log_key("unique-docs", 3),
        &serde_json::to_vec(&suffix).unwrap(),
    )
    .await
    .unwrap();
    let promoted = ha_engine(root.path(), &server, Some(2)).await;
    // Data must be intact before checking the missing task certificate.
    assert_eq!(
        promoted
            .get_or_load("docs")
            .unwrap()
            .reader()
            .searcher()
            .num_docs(),
        3
    );
    let answer = read(&promoted, number).await;
    promoted.graceful_shutdown().await;
    assert_eq!(answer, HaTaskRead::Published(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_review_table_row_needs_both_coverage_positions() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    acknowledged_write(&writer, "seed").await;
    let log = writer.ha_log().unwrap();
    let upload = log.index_upload("docs").unwrap();
    let sequence = upload.applied.load(Ordering::Acquire) + 10;
    let number = 7_000_000_001_002;
    crate::index::version_store::VersionStore::record_client_tasks(
        &root.path().join("docs"),
        &[crate::index::version_store::ClientTaskRow {
            number,
            last_seq: sequence,
        }],
    )
    .unwrap();
    // No uploader can advance to this synthetic, nonexistent sequence.
    upload.applied.store(sequence, Ordering::Release);
    assert_eq!(
        read(&writer, number).await,
        HaTaskRead::NotPublished,
        "applied alone certified the row"
    );
    upload.applied.store(sequence - 1, Ordering::Release);
    upload.confirmed.store(sequence, Ordering::Release);
    assert_eq!(
        read(&writer, number).await,
        HaTaskRead::NotPublished,
        "confirmed alone certified the row"
    );
    upload.applied.store(sequence, Ordering::Release);
    assert_eq!(read(&writer, number).await, HaTaskRead::Published(sequence));
    writer.graceful_shutdown().await;
}

/// Catch-up already parsed and applied the canonical rows; cold activation
/// must not scan that entire new local suffix again before becoming ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline6_review_startup_does_not_reread_the_catchup_suffix() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let source_root = tempfile::tempdir().unwrap();
    let source = ha_engine(source_root.path(), &server, Some(1)).await;
    let task = acknowledged_write(&source, "catchup").await;
    source.graceful_shutdown().await;
    drop(source);
    let root = tempfile::tempdir().unwrap();
    let follower = ha_engine(root.path(), &server, None).await;
    assert!(follower.get_document("docs", "catchup").unwrap().is_some());
    assert_eq!(
        read(&follower, task.numeric_id).await,
        HaTaskRead::Published(task.ha_source_seq().unwrap())
    );
    let oplog = follower.get_existing_oplog("docs").unwrap().unwrap();
    let segments = oplog.take_read_segments();
    follower.graceful_shutdown().await;
    assert_eq!(
        segments, 0,
        "startup read locally what catch-up had just applied"
    );
}

/// A snapshot carries certificates even though its old log rows were retired.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn ha_snapshot_task_table_raises_the_issuer_floor_without_certifying_future_rows() {
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let initial = IndexManager::new(root.path());
    initial.create_tenant("docs").unwrap();
    initial.graceful_shutdown().await;
    drop(initial);
    let number = chrono::Utc::now().timestamp_millis() + 600_000;
    crate::index::version_store::VersionStore::record_client_tasks(
        &root.path().join("docs"),
        &[crate::index::version_store::ClientTaskRow {
            number,
            last_seq: 1,
        }],
    )
    .unwrap();
    let follower = ha_engine(root.path(), &server, None).await;
    assert!(
        follower.ha_task_number_floor() >= number,
        "restored task ID can be issued again"
    );
    assert_eq!(
        read(&follower, number).await,
        HaTaskRead::NotPublished,
        "the certificate alone must never bypass applied and confirmed coverage"
    );
    follower.graceful_shutdown().await;
}

#[path = "client_task_repair_tests.rs"]
mod repair_tests;

#[path = "client_task_identity_tests.rs"]
mod identity_tests;
