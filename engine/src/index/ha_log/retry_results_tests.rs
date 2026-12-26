use super::*;
use crate::Document;
use serde_json::json;

fn record() -> Record {
    Record {
        index: "docs".into(),
        key: "a".repeat(64),
        fingerprint: "b".repeat(64),
        expires: now_ms() + RETENTION_MS,
        number: 0,
        ids: vec!["a".into(), "b".into()],
        at: chrono::Utc::now().to_rfc3339(),
        ..Record::default()
    }
}
async fn published(manager: &IndexManager, log: &HaLog, task: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !log
            .task_published(&manager.get_task(task).unwrap())
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("confirmed save must finish native application");
}
async fn unconfirmed_retry(manager: &Arc<IndexManager>, log: &Arc<HaLog>) {
    use crate::index::partial_update::{PartialPatch, RecordPatches};
    use crate::index::write_queue::WriteAction;
    let context = log.index_context("docs").unwrap();
    crate::index::ha_log::pipeline_tests::stop_remote_workers(&context).await;
    let pending = Record {
        key: "c".repeat(64),
        ids: vec!["a".into()],
        ..record()
    };
    let capture = Capture::new(pending.clone(), Some(context.generation())).unwrap();
    let patch = || {
        vec![WriteAction::PartialUpdate(RecordPatches::new(
            "a",
            vec![PartialPatch {
                body: json!({"count":{"_operation":"Increment","value":1}})
                    .as_object()
                    .unwrap()
                    .clone(),
                create_if_not_exists: true,
                position: None,
            }],
        ))]
    };
    let unacked = capture
        .run(manager.admit_ha_document_actions("docs", patch()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while manager.get_task(&unacked.id).unwrap().status != crate::types::TaskStatus::Succeeded {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!log
        .task_published(&manager.get_task(&unacked.id).unwrap())
        .unwrap());
    let root = tempfile::tempdir().unwrap();
    let follower = IndexManager::new(root.path());
    follower.create_tenant("docs").unwrap();
    let mut config = log.config.clone();
    config.poll_interval = Duration::from_secs(3600);
    follower.enable_ha_log(config).await.unwrap();
    let next = follower.ha_log().unwrap();
    assert!(next.promote(&follower, "docs", 2).await.unwrap());
    let oplog = follower.get_existing_oplog("docs").unwrap().unwrap();
    let ledger = Ledger::load(
        &oplog,
        &root.path().join("docs"),
        oplog.committed_seq().unwrap().unwrap(),
    )
    .unwrap();
    assert!(!ledger.entries.contains_key(&pending.key));
    let retry = Capture::new(
        pending,
        Some(next.index_context("docs").unwrap().generation()),
    )
    .unwrap();
    let accepted = retry
        .run(follower.admit_ha_document_actions("docs", patch()))
        .await
        .unwrap();
    follower.wait_for_write_durable(&accepted.id).await.unwrap();
    published(&follower, next, &accepted.id).await;
    assert_eq!(
        follower
            .get_document("docs", "a")
            .unwrap()
            .unwrap()
            .to_json()["count"],
        2
    );
    assert_ne!(accepted.numeric_id, unacked.numeric_id);
    let _ = crate::index::ha_log::fencing::observe_writer(
        manager,
        context.config(),
        "docs",
        &context.upload,
        true,
    )
    .await;
    assert!(log.admit("docs").is_err());
    assert!(!log
        .task_published(&manager.get_task(&unacked.id).unwrap())
        .unwrap_or(false));
    follower.graceful_shutdown().await;
}
#[tokio::test]
#[serial_test::serial]
async fn retry_reply_is_carried_by_the_save_frame() {
    let _credentials = crate::index::ha_log::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = crate::index::ha_log::pipeline_tests::PipelineOn::set(pipeline);
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) =
            crate::index::ha_log::tests::capture_writer_fixture(root.path()).await;
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        let permit = oplog.acquire_snapshot().await.unwrap();
        let capture = Capture::new(
            record(),
            Some(log.index_context("docs").unwrap().generation()),
        )
        .unwrap();
        let task = capture
            .run(manager.admit_documents_durable_wait(
                "docs",
                vec![
                    Document::from_json(&json!({"objectID":"a","count":1})).unwrap(),
                    Document::from_json(&json!({"objectID":"b","count":1})).unwrap(),
                ],
            ))
            .await
            .unwrap();
        if !pipeline {
            let store = crate::index::write_queue::admission::WriteAdmissionStore::open(
                root.path(),
                "docs",
            )
            .unwrap();
            let records = store.load_records().unwrap();
            let queued = records
                .iter()
                .find(|record| record.task_id == task.id)
                .unwrap();
            let info = queued.task_info();
            assert_eq!(
                info.ha_retry
                    .as_ref()
                    .expect("durable admission must keep retry identity")
                    .number,
                task.numeric_id
            );
        }
        drop(permit);
        manager.wait_for_write_durable(&task.id).await.unwrap();
        published(&manager, &log, &task.id).await;
        assert!(manager.get_task(&task.id).unwrap().ha_retry.is_none());
        assert!(log
            .task_published(&manager.get_task(&task.id).unwrap())
            .unwrap());
        let through = oplog.committed_seq().unwrap().unwrap();
        let ledger = Ledger::load(&oplog, &root.path().join("docs"), through).unwrap();
        let (_, replay) = ledger
            .entries
            .get(&record().key)
            .expect("save must carry its reply");
        assert_eq!(replay.number, task.numeric_id);
        assert_eq!(replay.ids, vec!["a", "b"]);
        let tenant = root.path().join("docs");
        checkpoint(&oplog, &tenant, &tenant, through).unwrap();
        oplog.rotate_segment_for_test().unwrap();
        oplog.truncate_before(through + 1).unwrap();
        assert!(oplog.read_retained_row(through).unwrap().is_none());
        let reopened = Ledger::load(&oplog, &tenant, through).unwrap();
        assert_eq!(reopened.entries[&record().key].1.ids, replay.ids);
        unconfirmed_retry(&manager, &log).await;
        manager.graceful_shutdown().await;
        // Synthetic unapplied rows belong to an isolated log, not a live pipeline.
        let raw = tempfile::tempdir().unwrap();
        let tenant = raw.path().join("docs");
        std::fs::create_dir(&tenant).unwrap();
        let oplog = Arc::new(
            crate::index::oplog::OpLog::open(&tenant.join("oplog"), "docs", "fixture").unwrap(),
        );
        // A durable ineligible frame reserves its ID without inventing success.
        let mut failed = replay.clone();
        failed.key = "d".repeat(64);
        failed.number += 1000;
        let mut rows = vec![crate::index::oplog::OpLogOperation::local(
            "task_complete",
            json!({}),
        )];
        super::frame_client_operations(&mut rows, failed.number, false).unwrap();
        attach(&mut rows, &failed).unwrap();
        let mut permit = oplog.acquire_finalization().await.unwrap();
        let receipts = oplog
            .append_operations_for_task("ineligible", rows)
            .unwrap();
        let seq = receipts.last().unwrap().seq;
        permit.advance_committed_seq(seq, [seq]).unwrap();
        permit.mark_safe();
        drop(permit);
        assert_eq!(
            Ledger::load(&oplog, &tenant, seq).unwrap().entries[&failed.key].0,
            0
        );
    }
}
#[test]
fn malformed_oversize_and_expired_retry_records_are_bounded() {
    let mut ledger = Ledger::default();
    let mut invalid = record();
    invalid.key.clear();
    assert!(Capture::new(invalid, None).is_err());
    let mut oversize = record();
    oversize.ids = vec!["x".repeat(MAX_REPLY)];
    assert!(Capture::new(oversize, None).is_err());
    let mut expired = record();
    expired.expires = now_ms() - 1;
    ledger.insert(1, expired).unwrap();
    ledger.prune();
    assert!(ledger.entries.is_empty());
    let mut refused = false;
    for n in 0..16_384 {
        let mut big = record();
        big.key = format!("{n:064x}");
        big.ids = vec!["x".repeat(64 * 1024)];
        if ledger.insert(n + 1, big).is_err() {
            refused = true;
            break;
        }
    }
    assert!(
        refused,
        "full retention must refuse, never evict live certificates"
    );
    assert!(ledger.entries.contains_key(&format!("{:064x}", 0)));
}

#[test]
fn retry_results_bulk_horizon_holds_5m_object_ids() {
    let mut ledger = Ledger::default();
    for batch in 0..5000 {
        let mut reply = record();
        reply.key = format!("{batch:064x}");
        reply.ids = vec!["x".repeat(36); 1000];
        ledger
            .insert(batch + 1, reply)
            .expect("ten-minute reply horizon must hold a 5M-record bulk import");
    }
    assert_eq!(ledger.entries.len(), 5000);
    assert!(ledger.entries.contains_key(&format!("{:064x}", 0)));
}

fn projection_log() -> (tempfile::TempDir, PathBuf, Arc<crate::index::oplog::OpLog>) {
    let root = tempfile::tempdir().unwrap();
    let tenant = root.path().join("docs");
    std::fs::create_dir(&tenant).unwrap();
    let log = Arc::new(
        crate::index::oplog::OpLog::open(&tenant.join("oplog"), "docs", "fixture").unwrap(),
    );
    (root, tenant, log)
}
async fn projection_row(log: &Arc<crate::index::oplog::OpLog>, key: Option<char>) -> u64 {
    let number = (log.current_seq() + 1) as i64;
    let mut rows = vec![crate::index::oplog::OpLogOperation::local(
        "delete",
        json!({"objectID":"a"}),
    )];
    super::frame_client_operations(&mut rows, number, true).unwrap();
    if let Some(key) = key {
        attach(
            &mut rows,
            &Record {
                key: key.to_string().repeat(64),
                number,
                ids: vec!["a".into()],
                ..record()
            },
        )
        .unwrap();
    }
    let mut permit = log.acquire_finalization().await.unwrap();
    let sequence = log
        .append_operations_for_task("projection", rows)
        .unwrap()
        .last()
        .unwrap()
        .seq;
    permit.advance_committed_seq(sequence, [sequence]).unwrap();
    permit.mark_safe();
    sequence
}
#[tokio::test]
#[serial_test::serial]
async fn retry_results_projection_cold_checkpoint_retains_reply() {
    let (_root, tenant, log) = projection_log();
    let through = projection_row(&log, Some('a')).await;
    // Fresh process: no Capture or Ledger reader has observed this certificate.
    assert!(
        checkpoint(&log, &tenant, &tenant, through).unwrap() > 0,
        "cold checkpoint skipped a retained reply"
    );
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(through + 1).unwrap();
    assert!(log.read_retained_row(through).unwrap().is_none());
    assert_eq!(
        Ledger::load(&log, &tenant, through).unwrap().entries[&"a".repeat(64)]
            .1
            .number,
        through as i64
    );
}
#[tokio::test]
#[serial_test::serial]
async fn retry_results_projection_empty_checkpoint_preserves_frontier() {
    let (_root, tenant, log) = projection_log();
    let first = projection_row(&log, None).await;
    assert!(
        checkpoint(&log, &tenant, &tenant, first).unwrap() > 0,
        "empty projection must retain its trim frontier"
    );
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(first + 1).unwrap();
    let next = projection_row(&log, Some('b')).await;
    assert_eq!(
        Ledger::load(&log, &tenant, next).unwrap().entries[&"b".repeat(64)]
            .1
            .number,
        next as i64
    );
}
#[tokio::test]
#[serial_test::serial]
async fn retry_results_projection_missing_suffix_never_authorizes_absence() {
    let (_root, tenant, log) = projection_log();
    let first = projection_row(&log, Some('a')).await;
    Ledger::load(&log, &tenant, first).unwrap();
    checkpoint(&log, &tenant, &tenant, first).unwrap();
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(first + 1).unwrap();
    let missing = projection_row(&log, Some('b')).await;
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(missing + 1).unwrap();
    let last = projection_row(&log, Some('c')).await;
    assert!(
        Ledger::load(&log, &tenant, last).is_err(),
        "missing protected history was treated as an absent request ID"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn retry_results_projection_legacy_trim_bootstraps_before_protected_save() {
    let (_root, tenant, log) = projection_log();
    let legacy = projection_row(&log, None).await;
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(legacy + 1).unwrap();
    let saved = projection_row(&log, Some('d')).await;
    let recovered = Ledger::load(&log, &tenant, saved)
        .expect("a pre-feature retained floor must not disable new protected saves");
    assert_eq!(recovered.entries[&"d".repeat(64)].1.number, saved as i64);
    checkpoint(&log, &tenant, &tenant, saved).unwrap();
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(saved + 1).unwrap();
    assert_eq!(
        Ledger::load(&log, &tenant, saved).unwrap().entries[&"d".repeat(64)]
            .1
            .number,
        saved as i64
    );
}

#[tokio::test]
#[serial_test::serial]
async fn retry_results_projection_checkpoint_appearing_during_bootstrap_is_loaded() {
    let (_root, tenant, log) = projection_log();
    let saved = projection_row(&log, Some('a')).await;
    let source = tenant.clone();
    let copy = log.clone();
    BEFORE_BOOTSTRAP.insert(
        tenant.clone(),
        Box::new(move || {
            checkpoint(&copy, &source, &source, saved).unwrap();
            copy.rotate_segment_for_test().unwrap();
            copy.truncate_before(saved + 1).unwrap();
        }),
    );
    let loaded = Ledger::load(&log, &tenant, saved).unwrap();
    assert!(log.read_retained_row(saved).unwrap().is_none());
    assert!(
        loaded.entries.contains_key(&"a".repeat(64)),
        "concurrent checkpoint was mistaken for an absent request ID"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn recovered_receipt_frontier_wait_is_bounded_and_rejects_held_copies() {
    let _credentials = crate::index::ha_log::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) =
        crate::index::ha_log::tests::capture_writer_fixture(root.path()).await;
    let task = manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&json!({"objectID":"receipt"})).unwrap()],
        )
        .await
        .unwrap();
    published(&manager, &log, &task.id).await;
    let context = log.index_context("docs").unwrap();
    let sequence = manager.get_task(&task.id).unwrap().ha_source_seq().unwrap();
    let start = tokio::time::Instant::now();
    assert!(matches!(
        wait_published(
            &log,
            &context,
            sequence + 1,
            start + Duration::from_millis(20),
        )
        .await,
        Err(FlapjackError::WriteAckTimeout)
    ));
    assert!(start.elapsed() < Duration::from_secs(1));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    wait_published(&log, &context, sequence, deadline)
        .await
        .unwrap();
    assert!(wait_published(&log, &context, sequence, start)
        .await
        .is_err());
    assert!(wait_published(&log, &context, 0, deadline).await.is_err());
    context.hold("fixture held after publication");
    assert!(wait_published(&log, &context, sequence, deadline)
        .await
        .is_err());
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial]
async fn recovered_wait_observes_separate_frontiers_and_exact_deadline() {
    let _credentials = crate::index::ha_log::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) =
        crate::index::ha_log::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    crate::index::ha_log::pipeline_tests::stop_remote_workers(&context).await;
    manager.graceful_shutdown().await;
    tokio::time::pause();
    let applied = &context.upload.applied;
    let confirmed = &context.upload.confirmed;
    for (first, second) in [(applied, confirmed), (confirmed, applied)] {
        let previous = applied.load(Ordering::Acquire);
        let sequence = previous.max(confirmed.load(Ordering::Acquire)) + 1;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        let waiting = wait_published(&log, &context, sequence, deadline);
        tokio::pin!(waiting);
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        first.store(sequence, Ordering::Release);
        tokio::time::advance(Duration::from_millis(5)).await;
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        second.store(sequence, Ordering::Release);
        tokio::time::advance(Duration::from_millis(5)).await;
        let result = futures::poll!(waiting.as_mut());
        assert!(matches!(result, std::task::Poll::Ready(Ok(()))));
    }
    let sequence = applied.load(Ordering::Acquire) + 1;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
    let waiting = wait_published(&log, &context, sequence, deadline);
    tokio::pin!(waiting);
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(19)).await;
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(tokio::time::Instant::now(), deadline);
    assert!(matches!(
        wait_published(&log, &context, sequence, deadline).await,
        Err(FlapjackError::WriteAckTimeout)
    ));
    // advance changes the clock before all expired timers have been driven.
    tokio::time::sleep_until(deadline).await;
    let result = futures::poll!(waiting.as_mut());
    assert!(matches!(
        result,
        std::task::Poll::Ready(Err(FlapjackError::WriteAckTimeout))
    ));
}
