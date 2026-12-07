//! A failed native batch must not leak its staged vectors into a later commit.
use super::*;
use crate::index::settings::IndexSettings;
use crate::types::{Document, TaskInfo, TaskStatus};
use serde_json::json;

struct PipelineOff(Option<std::ffi::OsString>);

impl PipelineOff {
    fn new() -> Self {
        let previous = std::env::var_os("FLAPJACK_HA_PIPELINE");
        std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
        Self(previous)
    }
}

impl Drop for PipelineOff {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var("FLAPJACK_HA_PIPELINE", value),
            None => std::env::remove_var("FLAPJACK_HA_PIPELINE"),
        }
    }
}

fn record(id: &str, title: &str, vector: [f32; 3]) -> Document {
    Document::from_json(&json!({
        "objectID":id, "title":title, "_vectors":{"default":vector}
    }))
    .unwrap()
}

struct SavedGraphRefusal {
    graph: PathBuf,
    saved: PathBuf,
}

impl SavedGraphRefusal {
    fn new(root: &Path) -> Self {
        let graph = root.join("docs/vectors/index.usearch");
        let saved = graph.with_extension("accepted-baseline");
        std::fs::rename(&graph, &saved).unwrap();
        if let Err(error) = std::fs::create_dir(&graph) {
            std::fs::rename(&saved, &graph).unwrap();
            panic!("could not install root-proof vector read refusal: {error}");
        }
        Self { graph, saved }
    }

    fn restore(self) {
        std::fs::remove_dir(&self.graph).unwrap();
        std::fs::rename(&self.saved, &self.graph).unwrap();
    }
}

impl Drop for SavedGraphRefusal {
    fn drop(&mut self) {
        if self.saved.exists() {
            let _ = std::fs::remove_dir(&self.graph);
            let _ = std::fs::rename(&self.saved, &self.graph);
        }
    }
}

async fn settle_failed_batch(
    manager: &IndexManager,
    failed: &TaskInfo,
    refused_graph: Option<SavedGraphRefusal>,
) {
    let refusal = manager.wait_for_write_durable(&failed.id).await;
    assert!(matches!(refusal, Err(FlapjackError::Tantivy(_))));
    assert!(matches!(
        manager.get_task(&failed.id).unwrap().status,
        TaskStatus::Failed(_)
    ));
    // Join the real failed worker, retaining this manager's serving cache.
    assert!(manager.drain_all_write_queues().await.is_err());
    assert!(!manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .recovery_required());
    if let Some(refused_graph) = refused_graph {
        refused_graph.restore();
    }
}

async fn failed_batch_then_good_write(
    root: &Path,
    manager: Arc<IndexManager>,
    config: Option<HaLogConfig>,
    retry_restore: bool,
) {
    let settings = IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    };
    if config.is_some() {
        let index = manager.get_or_load("docs").unwrap();
        let task = manager
            .admit_ha_metadata_action_wait(
                "docs",
                &index,
                metadata::MetadataAction {
                    operation: "settings".into(),
                    payload: serde_json::to_value(settings).unwrap(),
                    replay: None,
                    client: None,
                },
                None,
            )
            .await
            .unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
    } else {
        settings.save(root.join("docs/settings.json")).unwrap();
    }
    manager
        .add_documents_durable(
            "docs",
            vec![
                record("stable", "accepted-stable", [1., 0., 0.]),
                record("same", "accepted-old", [0., 1., 0.]),
            ],
        )
        .await
        .unwrap();
    let refused_graph = retry_restore.then(|| SavedGraphRefusal::new(root));
    let fault = crate::index::write_queue::fail_next_commit_for_test("docs");
    let failed = manager
        .add_documents(
            "docs",
            vec![
                record("same", "failed-replacement", [0., 0., 1.]),
                record("orphan", "failed-new", [0., 0., 1.]),
            ],
        )
        .unwrap();
    settle_failed_batch(&manager, &failed, refused_graph).await;
    assert!(fault.was_triggered());
    drop(fault);
    if let Some(log) = manager.ha_log() {
        log.index_context("docs").unwrap().pipeline_check().unwrap();
    }
    manager
        .add_documents_durable(
            "docs",
            vec![record("later", "accepted-later", [1., 0., 0.])],
        )
        .await
        .unwrap();
    manager.graceful_shutdown().await;
    drop(manager);

    let reopened = IndexManager::new(root);
    if let Some(config) = config {
        reopened.enable_ha_log(config).await.unwrap();
    }
    for (id, title) in [
        ("stable", "accepted-stable"),
        ("same", "accepted-old"),
        ("later", "accepted-later"),
    ] {
        assert_eq!(
            reopened
                .get_document("docs", id)
                .unwrap()
                .unwrap()
                .to_json()["title"],
            title,
            "accepted native record changed across compensation and restart"
        );
    }
    assert!(reopened.get_document("docs", "orphan").unwrap().is_none());
    let vectors = reopened.get_vector_index("docs").unwrap();
    let (orphan, replaced, stable, later, count) = {
        let vectors = vectors.read().unwrap();
        (
            vectors.get("orphan").unwrap(),
            vectors.get("same").unwrap(),
            vectors.get("stable").unwrap(),
            vectors.get("later").unwrap(),
            vectors.len(),
        )
    };
    reopened.graceful_shutdown().await;
    assert_eq!(stable, Some(vec![1., 0., 0.]));
    assert_eq!(later, Some(vec![1., 0., 0.]));
    assert!(
        orphan.is_none(),
        "a later save persisted the failed batch vector"
    );
    assert_eq!(replaced, Some(vec![0., 1., 0.]));
    assert_eq!(count, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensated_vectors_ha_pipeline_off_survive_a_later_save_and_restart() {
    let _credentials = tests::Credentials::local();
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = tests::capture_writer_fixture(root.path()).await;
    assert!(!log.config.pipeline_enabled());
    let config = log.config.clone();
    drop(log); // The manager is the sole old runtime owner before the real restart.
    failed_batch_then_good_write(root.path(), manager, Some(config), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensated_vectors_ordinary_survive_a_later_save_and_restart() {
    let _credentials = tests::Credentials::local();
    std::env::set_var("FLAPJACK_HA_S3_LOG", "0");
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    assert!(manager.ha_log().is_none());
    failed_batch_then_good_write(root.path(), manager, None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensated_vectors_ignore_a_temporary_saved_file_refusal() {
    let _credentials = tests::Credentials::local();
    std::env::set_var("FLAPJACK_HA_S3_LOG", "0");
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    failed_batch_then_good_write(root.path(), manager, None, true).await;
}

async fn ordinary_compensation_manager(root: &Path) -> Arc<IndexManager> {
    let manager = IndexManager::new(root);
    manager.create_tenant("docs").unwrap();
    IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    }
    .save(root.join("docs/settings.json"))
    .unwrap();
    manager
        .add_documents_durable("docs", vec![record("stable", "accepted", [1., 0., 0.])])
        .await
        .unwrap();
    manager
}

async fn compensation_preserves_memory_only_vector(partial_stage: bool) {
    let _credentials = tests::Credentials::local();
    std::env::set_var("FLAPJACK_HA_S3_LOG", "0");
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let manager = ordinary_compensation_manager(root.path()).await;
    let refused = SavedGraphRefusal::new(root.path());
    // Ordinary persistence failures are logged after the native commit; this
    // task really succeeds with its vector present only in serving memory.
    manager
        .add_documents_durable(
            "docs",
            vec![record("memory-only", "accepted", [0., 1., 0.])],
        )
        .await
        .unwrap();
    assert_eq!(
        manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("memory-only")
            .unwrap(),
        Some(vec![0., 1., 0.])
    );
    refused.restore();
    let fault = crate::index::write_queue::fail_next_finalization_for_test(
        "docs",
        if partial_stage {
            crate::index::write_queue::FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit
        } else {
            crate::index::write_queue::FinalizationFaultPoint::BeforeTantivyCommit
        },
    );
    let failed = manager
        .add_documents("docs", vec![record("rejected", "failed", [0., 0., 1.])])
        .unwrap();
    assert!(manager.wait_for_write_durable(&failed.id).await.is_err());
    assert!(fault.was_triggered());
    drop(fault);
    assert!(manager.drain_all_write_queues().await.is_err());
    manager
        .add_documents_durable("docs", vec![record("later", "accepted", [1., 0., 0.])])
        .await
        .unwrap();
    manager.graceful_shutdown().await;
    drop(manager);
    let reopened = IndexManager::new(root.path());
    assert!(reopened
        .get_document("docs", "memory-only")
        .unwrap()
        .is_some());
    let vectors = reopened.get_vector_index("docs").unwrap();
    assert_eq!(
        vectors.read().unwrap().get("memory-only").unwrap(),
        Some(vec![0., 1., 0.]),
        "compensation discarded an acknowledged vector that was absent from the saved baseline"
    );
    assert!(vectors.read().unwrap().get("rejected").unwrap().is_none());
    reopened.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensation_review_saved_file_refusal_cannot_skip_failed_task_settlement() {
    let _credentials = tests::Credentials::local();
    std::env::set_var("FLAPJACK_HA_S3_LOG", "0");
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let manager = ordinary_compensation_manager(root.path()).await;
    let refused = SavedGraphRefusal::new(root.path());
    let fault = crate::index::write_queue::fail_next_commit_for_test("docs");
    let failed = manager
        .add_documents("docs", vec![record("rejected", "failed", [0., 0., 1.])])
        .unwrap();
    // Join the exact worker; no deadline retry can convert Processing to a
    // false acknowledgement before the failure and undo are inspected.
    assert!(manager.drain_all_write_queues().await.is_err());
    assert!(fault.was_triggered());
    assert!(matches!(
        manager.get_task(&failed.id).unwrap().status,
        TaskStatus::Failed(_)
    ));
    assert!(manager
        .get_vector_index("docs")
        .unwrap()
        .read()
        .unwrap()
        .get("rejected")
        .unwrap()
        .is_none());
    assert!(!manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .recovery_required());
    refused.restore();
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensation_review_keeps_acknowledged_vectors_missing_from_saved_files() {
    compensation_preserves_memory_only_vector(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensation_review_partial_staging_preserves_acknowledged_vectors() {
    compensation_preserves_memory_only_vector(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn compensation_ha_deferred_add_failure_retracts_both_clients() {
    let _credentials = tests::Credentials::local();
    let _pipeline = PipelineOff::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = tests::capture_writer_fixture(root.path()).await;
    let index = manager.get_or_load("docs").unwrap();
    let settings = IndexSettings {
        embedders: Some(std::collections::HashMap::from([
            (
                "default".into(),
                json!({"source":"userProvided", "dimensions":3}),
            ),
            (
                "other".into(),
                json!({"source":"userProvided", "dimensions":4}),
            ),
        ])),
        ..Default::default()
    };
    let task = manager
        .admit_ha_metadata_action_wait(
            "docs",
            &index,
            metadata::MetadataAction {
                operation: "settings".into(),
                payload: serde_json::to_value(settings).unwrap(),
                replay: None,
                client: None,
            },
            None,
        )
        .await
        .unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    manager
        .add_documents_durable("docs", vec![record("stable", "accepted", [1., 0., 0.])])
        .await
        .unwrap();
    let mut gate = native_phase_test_gate::NativePhaseGate::new("docs", || {});
    let hook =
        crate::index::write_queue::set_before_tantivy_commit_hook_for_test("docs", gate.hook());
    let preceding = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&json!({"objectID":"preceding"})).unwrap()],
        )
        .unwrap();
    assert!(
        gate.reached().await,
        "worker did not park before the preceding commit"
    );
    // Both distinct client tasks are queued while the sole worker is parked.
    let healthy = manager
        .add_documents("docs", vec![record("healthy", "same-batch", [0., 1., 0.])])
        .unwrap();
    let invalid = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&json!({
                "objectID":"invalid", "_vectors":{"other":[1.,0.,0.,0.]}
            }))
            .unwrap()],
        )
        .unwrap();
    gate.release();
    manager.wait_for_write_durable(&preceding.id).await.unwrap();
    for task in [&healthy, &invalid] {
        assert!(manager.wait_for_write_durable(&task.id).await.is_err());
        assert!(matches!(
            manager.get_task(&task.id).unwrap().status,
            TaskStatus::Failed(_)
        ));
    }
    assert!(manager.drain_all_write_queues().await.is_err());
    drop(hook);
    log.index_context("docs").unwrap().pipeline_check().unwrap();
    let vectors = manager.get_vector_index("docs").unwrap();
    for id in ["healthy", "invalid"] {
        assert!(manager.get_document("docs", id).unwrap().is_none());
        assert!(vectors.read().unwrap().get(id).unwrap().is_none());
    }
    assert_eq!(
        vectors.read().unwrap().get("stable").unwrap(),
        Some(vec![1., 0., 0.])
    );
    manager
        .add_documents_durable("docs", vec![record("later", "accepted", [0., 0., 1.])])
        .await
        .unwrap();
    let config = log.config.clone();
    manager.graceful_shutdown().await;
    drop(vectors);
    drop(index);
    drop(log);
    drop(manager);
    let reopened = IndexManager::new(root.path());
    reopened.enable_ha_log(config).await.unwrap();
    // Differing-dimension embedders intentionally exercise the shared native
    // graph's add refusal. That unsupported combination also fails the existing
    // configured-dimension fingerprint on cold lookup; inspect persisted points
    // directly so this proof cannot mistake that cache miss for vector removal.
    let persisted = crate::vector::index::VectorIndex::load(
        &root.path().join("docs/vectors"),
        usearch::ffi::MetricKind::Cos,
    )
    .unwrap();
    for id in ["healthy", "invalid"] {
        assert!(reopened.get_document("docs", id).unwrap().is_none());
        assert!(persisted.get(id).unwrap().is_none());
    }
    assert_eq!(persisted.get("stable").unwrap(), Some(vec![1., 0., 0.]));
    assert_eq!(persisted.get("later").unwrap(), Some(vec![0., 0., 1.]));
    assert_eq!(persisted.len(), 2);
    assert!(reopened.get_document("docs", "stable").unwrap().is_some());
    assert!(reopened
        .get_document("docs", "preceding")
        .unwrap()
        .is_some());
    assert!(reopened.get_document("docs", "later").unwrap().is_some());
    reopened.graceful_shutdown().await;
}
