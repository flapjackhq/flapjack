use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn registered_ha_follower_no_effect_groups_preserve_commits_and_certificates() {
    let _credentials = super::super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        let source_root = tempfile::tempdir().unwrap();
        let (_server, writer, source_log) =
            super::super::tests::capture_writer_fixture(source_root.path()).await;
        let root = tempfile::tempdir().unwrap();
        let follower = IndexManager::new(root.path());
        follower.create_tenant("docs").unwrap();
        let mut config = source_log.config.clone();
        config.poll_interval = Duration::from_secs(3600);
        follower.enable_ha_log(config).await.unwrap();
        let log = Arc::clone(follower.ha_log().unwrap());
        let context = log.index_context("docs").unwrap();
        assert_eq!(context.config().pipeline_enabled(), pipeline);
        // Only the explicit follow_once calls below may advance this fixture.
        super::stop_remote_workers(&context).await;
        roles::follow_once(&follower, context.config(), "docs", &context.upload)
            .await
            .unwrap();
        assert!(follower.get_document("docs", "seed").unwrap().is_some());
        let index = follower.get_or_load("docs").unwrap();
        let commits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&commits);
        let counting = Arc::new(AtomicBool::new(false));
        let active = Arc::clone(&counting);
        let reloads = index.reload_count_for_test.load(Ordering::Relaxed);
        let doc = |id: &str| {
            Document::from_json(&serde_json::json!({"objectID":id,"marker":id})).unwrap()
        };
        let mut tasks = vec![writer
            .add_documents_durable("docs", vec![doc("before")])
            .await
            .unwrap()];
        for _ in 0..8 {
            tasks.push(writer.make_noop_task_durable("docs").await.unwrap());
        }
        assert!(writer.wait_for_pending_tasks(Duration::from_secs(5)).await);
        let mut gate =
            pipeline.then(|| native_phase_test_gate::NativePhaseGate::new("docs", || {}));
        let phase = gate.as_ref().map(|gate| gate.hook());
        let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
            "docs",
            Arc::new(move |tenant| {
                if let Some(phase) = &phase {
                    phase(tenant);
                }
                if active.load(Ordering::Acquire) {
                    counted.fetch_add(1, Ordering::Relaxed);
                }
            }),
        );
        tasks.push(
            writer
                .add_documents_durable("docs", vec![doc("after")])
                .await
                .unwrap(),
        );
        let entered = if let Some(gate) = &mut gate {
            gate.reached().await
        } else {
            true
        };
        let held_after_ack = !pipeline
            || writer.get_task(&tasks.last().unwrap().id).unwrap().status
                != crate::types::TaskStatus::Succeeded;
        if let Some(gate) = &mut gate {
            gate.release();
        }
        let settled = writer.wait_for_pending_tasks(Duration::from_secs(5)).await;
        assert!(
            entered && held_after_ack,
            "pipeline ACK did not precede held APPLY"
        );
        assert!(
            settled,
            "source APPLY did not finish before follower measurement"
        );
        assert_eq!(
            writer.get_task(&tasks.last().unwrap().id).unwrap().status,
            crate::types::TaskStatus::Succeeded
        );
        // This hook is tenant-global, so a remote ACK alone does not exclude
        // the source's own APPLY. Start counting only after it is published.
        counting.store(true, Ordering::Release);
        roles::follow_once(&follower, context.config(), "docs", &context.upload)
            .await
            .unwrap();
        counting.store(false, Ordering::Release);
        assert_eq!(commits.load(Ordering::Relaxed), 1, "pipeline={pipeline}");
        assert_eq!(
            index.reload_count_for_test.load(Ordering::Relaxed) - reloads,
            1,
            "pipeline={pipeline}"
        );
        for _ in 0..8 {
            tasks.push(writer.make_noop_task_durable("docs").await.unwrap());
        }
        counting.store(true, Ordering::Release);
        roles::follow_once(&follower, context.config(), "docs", &context.upload)
            .await
            .unwrap();
        counting.store(false, Ordering::Release);
        let final_commits = commits.load(Ordering::Relaxed);
        let final_reloads = index.reload_count_for_test.load(Ordering::Relaxed) - reloads;
        let rows = writer
            .get_existing_oplog("docs")
            .unwrap()
            .unwrap()
            .read_since(0)
            .unwrap();
        for task in &tasks {
            let expected = rows
                .iter()
                .find(|row| {
                    task_numbers::TaskFrame::read(&row.payload)
                        .unwrap()
                        .is_some_and(|frame| frame.number == task.numeric_id)
                })
                .unwrap()
                .seq;
            assert_eq!(
                log.client_task_after_restart(&follower, "docs", &task.numeric_id.to_string())
                    .await,
                task_numbers::HaTaskRead::Published(expected),
                "pipeline={pipeline} task={}",
                task.numeric_id
            );
        }
        assert_eq!(index.reader().searcher().num_docs(), 3);
        follower.graceful_shutdown().await;
        writer.graceful_shutdown().await;
        assert_eq!(
            final_commits, 1,
            "pure marker group committed; pipeline={pipeline}"
        );
        assert_eq!(
            final_reloads, 1,
            "pure marker group reloaded; pipeline={pipeline}"
        );
    }
}

/// The HTTP restore builds an isolated manager, then binds its replay queue
/// before applying the log tail. Count that exact path, not a bare queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn production_restore_no_effect_groups_preserve_commits_and_certificates() {
    let _credentials = super::super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        let source_root = tempfile::tempdir().unwrap();
        let (_server, writer, source_log) =
            super::super::tests::capture_writer_fixture(source_root.path()).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        assert!(manager.ha_log().is_none());
        source_log
            .config
            .prepare_replay_queue(&manager, "docs")
            .unwrap();
        assert!(manager
            .get_existing_oplog("docs")
            .unwrap()
            .unwrap()
            .ha_index_context()
            .is_some());
        let index = manager.get_or_load("docs").unwrap();
        let commits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&commits);
        let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
            "docs",
            Arc::new(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let reloads = index.reload_count_for_test.load(Ordering::Relaxed);
        let row = |seq: u64, document: bool| {
            let mut payload = if document {
                serde_json::json!({"objectID":"restored","body":{"objectID":"restored","marker":"kept"}})
            } else {
                serde_json::json!({})
            };
            task_numbers::TaskFrame {
                number: 800 + seq as i64,
                ordinal: 0,
                total: 1,
                eligible: true,
            }
            .insert(&mut payload)
            .unwrap();
            crate::index::oplog::OpLogEntry {
                seq,
                timestamp_ms: 1,
                node_id: "source".into(),
                tenant_id: "docs".into(),
                op_type: if document { "upsert" } else { "task_complete" }.into(),
                payload,
            }
        };
        let markers = (1..=8).map(|seq| row(seq, false)).collect::<Vec<_>>();
        manager.replay_ha_entries("docs", &markers).await.unwrap();
        assert_eq!(
            commits.load(Ordering::Relaxed),
            0,
            "marker group committed; pipeline={pipeline}"
        );
        assert_eq!(
            index.reload_count_for_test.load(Ordering::Relaxed),
            reloads,
            "marker group reloaded; pipeline={pipeline}"
        );
        assert_eq!(
            manager
                .get_existing_oplog("docs")
                .unwrap()
                .unwrap()
                .committed_seq()
                .unwrap(),
            Some(8)
        );
        for seq in 1..=8 {
            assert_eq!(
                crate::index::version_store::VersionStore::read_client_task(
                    &root.path().join("docs"),
                    800 + seq as i64
                ),
                crate::index::version_store::ClientTaskRead::Published(seq),
                "marker durable certificate; pipeline={pipeline}"
            );
        }
        manager
            .replay_ha_entries("docs", &[row(9, false), row(10, true)])
            .await
            .unwrap();
        assert_eq!(
            commits.load(Ordering::Relaxed),
            1,
            "mixed group commits; pipeline={pipeline}"
        );
        assert_eq!(
            index.reload_count_for_test.load(Ordering::Relaxed) - reloads,
            1,
            "mixed group reloads; pipeline={pipeline}"
        );
        assert_eq!(index.reader().searcher().num_docs(), 1);
        manager.graceful_shutdown().await;
        writer.graceful_shutdown().await;
        for seq in 1..=10 {
            assert_eq!(
                crate::index::version_store::VersionStore::read_client_task(
                    &root.path().join("docs"),
                    800 + seq as i64
                ),
                crate::index::version_store::ClientTaskRead::Published(seq),
                "restart-safe durable certificate; pipeline={pipeline}"
            );
        }
    }
}
