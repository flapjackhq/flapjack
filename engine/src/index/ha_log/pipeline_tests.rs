use super::*;
use crate::index::oplog::OpLogOperation;
use crate::index::write_queue::{fail_next_finalization_for_test, FinalizationFaultPoint};
use crate::types::{Document, TaskStatus};

pub(super) struct PipelineOn(Option<std::ffi::OsString>);

impl PipelineOn {
    pub(super) fn new() -> Self {
        let previous = std::env::var_os("FLAPJACK_HA_PIPELINE");
        std::env::set_var("FLAPJACK_HA_PIPELINE", "1");
        Self(previous)
    }
}

impl Drop for PipelineOn {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var("FLAPJACK_HA_PIPELINE", value),
            None => std::env::remove_var("FLAPJACK_HA_PIPELINE"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_numbers_once_in_channel_order_while_apply_is_blocked() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::tests::capture_writer_fixture(root.path()).await;
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.current_seq();
    let permit = oplog.acquire_snapshot().await.unwrap();
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runtime = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        for client in 0..8 {
            let manager = Arc::clone(&manager);
            let order = Arc::clone(&order);
            let runtime = runtime.clone();
            scope.spawn(move || {
                let _runtime = runtime.enter();
                // Observe the actual successful channel admission order, not
                // thread start order or task-number allocation order.
                let mut order = order.lock().unwrap();
                let task = manager
                    .add_documents(
                        "docs",
                        (0..2)
                            .map(|row| {
                                Document::from_json(&serde_json::json!({
                                    "objectID":format!("client-{client}-{row}"), "marker":"numbered"
                                }))
                                .unwrap()
                            })
                            .collect(),
                    )
                    .unwrap();
                order.push(task.id);
            });
        }
    });
    let order = { order.lock().unwrap().clone() };
    let through = baseline + 16;
    let numbered_while_held = tokio::time::timeout(Duration::from_secs(2), async {
        while oplog.current_seq() < through {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let succeeded_while_held = order.iter().any(|id| {
        manager
            .get_task(id)
            .is_ok_and(|task| task.status == TaskStatus::Succeeded)
    });
    drop(permit);
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        while !order.iter().all(|id| {
            manager
                .get_task(id)
                .is_ok_and(|task| task.status == TaskStatus::Succeeded)
        }) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let rows = oplog.read_since(baseline).unwrap();
    manager.graceful_shutdown().await;
    assert!(
        numbered_while_held,
        "NUMBERING waited for APPLY's finalization permit"
    );
    assert!(
        !succeeded_while_held,
        "slice 4 must still wait for application"
    );
    assert!(finished);
    assert_eq!(
        rows.iter().map(|r| r.seq).collect::<Vec<_>>(),
        (baseline + 1..=through).collect::<Vec<_>>()
    );
    let expected = order
        .iter()
        .flat_map(|id| [Some(id.clone()), Some(id.clone())])
        .collect::<Vec<_>>();
    assert_eq!(
        rows.iter()
            .map(|r| r.payload["_flapjack_task_id"].as_str().map(str::to_owned))
            .collect::<Vec<_>>(),
        expected
    );
    for pair in rows.chunks_exact(2) {
        for (ordinal, row) in pair.iter().enumerate() {
            let frame = task_numbers::TaskFrame::read(&row.payload)
                .unwrap()
                .unwrap();
            assert_eq!(frame.ordinal, ordinal);
            assert_eq!(frame.total, 2);
            assert!(frame.eligible);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_numbered_apply_failure_holds_without_failing_or_retracting_task() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.current_seq();
    let _fault = fail_next_finalization_for_test(
        "docs",
        FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit,
    );
    let task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"failed-apply", "marker":"must-replay"
            }))
            .unwrap()],
        )
        .unwrap();
    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let held = context.upload.held.lock().unwrap().is_some();
            let terminal = manager.get_task(&task.id).is_ok_and(|task| {
                matches!(task.status, TaskStatus::Succeeded | TaskStatus::Failed(_))
            });
            if held || terminal {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let status = manager.get_task(&task.id).unwrap().status;
    let held = context.upload.held.lock().unwrap().is_some();
    let before = oplog.read_since(baseline).unwrap();
    let later = manager.add_documents(
        "docs",
        vec![Document::from_json(&serde_json::json!({
            "objectID":"after-hold"
        }))
        .unwrap()],
    );
    manager.graceful_shutdown().await;
    let after = oplog.read_since(baseline).unwrap();
    assert!(settled);
    assert!(
        held,
        "an error after numbering must hold the captured generation"
    );
    assert!(!matches!(status, TaskStatus::Failed(_)));
    assert!(later.is_err(), "a held pipeline admitted another operation");
    assert_eq!(before.len(), 1, "numbered row was retracted");
    assert_eq!(before[0].payload["objectID"], "failed-apply");
    assert_eq!(
        after.iter().map(|r| r.seq).collect::<Vec<_>>(),
        before.iter().map(|r| r.seq).collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_snapshot_uses_newest_confirmed_boundary_at_or_below_applied() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.committed_seq().unwrap().unwrap();
    // Own the journal before exposing the manually constructed durable tail.
    let mut journal = context.upload.journal.lock().await;
    let mut payload = serde_json::json!({"objectID":"unapplied","body":{"objectID":"unapplied"}});
    task_numbers::TaskFrame {
        number: task_numbers::max_number(&oplog.read_since(0).unwrap()).unwrap() + 1,
        ordinal: 0,
        total: 1,
        eligible: true,
    }
    .insert(&mut payload)
    .unwrap();
    oplog
        .append_task_group(vec![(
            "snapshot-tail".into(),
            vec![OpLogOperation::local("upsert", payload)],
        )])
        .unwrap();
    oplog.raise_ha_upload_ceiling(baseline + 1).unwrap();
    let previous_slot = journal.cursor.slot;
    let object = LogObject::new(
        "docs",
        &journal.identity,
        &journal.cursor,
        oplog.read_since(baseline).unwrap(),
        &journal.own_writer_id,
        journal.leadership.promotion_number,
    )
    .unwrap();
    let bytes = serde_json::to_vec(&object).unwrap();
    let cursor = object
        .validate_after("docs", &journal.identity, &journal.cursor)
        .unwrap();
    let key = log_key(&journal.identity, object.slot);
    journal.pending = Some(object);
    journal.pending_wire = Some(String::from_utf8(bytes.clone()).unwrap());
    let state = root.path().join("docs").join(STATE_FILE);
    journal.save(&state).unwrap();
    context.upload.config.create(&key, &bytes).await.unwrap();
    confirm_journal(&mut journal, cursor, &state, &context.upload).unwrap();
    let capture = log
        .capture_snapshot_context(&manager, &context, &mut SnapshotMetrics::default())
        .await;
    let coordinates = capture
        .as_ref()
        .map(|capture| {
            (
                capture.contents_seq,
                capture.note.cursor.source_seq,
                capture.note.cursor.slot,
            )
        })
        .map_err(|error| error.to_string());
    drop(capture);
    manager.graceful_shutdown().await;
    assert_eq!(coordinates.unwrap(), (baseline, baseline, previous_slot));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_metadata_append_parks_numbering_until_its_effect_is_committed() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::tests::capture_writer_fixture(root.path()).await;
    let gate = root.path().join("metadata-effect");
    std::fs::write(
        gate.with_extension("index-path"),
        root.path().join("docs").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    std::fs::write(gate.with_extension("armed"), b"armed").unwrap();
    std::env::set_var("FLAPJACK_HA_TEST_METADATA_EFFECT_GATE", &gate);
    let index = manager.get_or_load("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.committed_seq().unwrap().unwrap();
    let task = manager
        .admit_ha_metadata_action_wait(
            "docs",
            &index,
            metadata::MetadataAction {
                operation: "settings".into(),
                payload: serde_json::json!({"searchableAttributes":["title"]}),
                replay: None,
                client: None,
            },
            None,
        )
        .await
        .unwrap();
    let reached = tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.with_extension("reached").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let mut later = Vec::new();
    for n in 0..8 {
        later.push(
            manager
                .add_documents(
                    "docs",
                    vec![Document::from_json(&serde_json::json!({
                        "objectID": format!("after-settings-{n}"), "title":"new policy"
                    }))
                    .unwrap()],
                )
                .unwrap(),
        );
    }
    std::fs::write(gate.with_extension("expected-task"), task.id.as_bytes()).unwrap();
    let numbering_waited = tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.with_extension("numbering-waiting").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let observed_task = std::fs::read_to_string(gate.with_extension("numbering-waiting")).ok();
    let held_tail = oplog.current_seq();
    let held_commit = oplog.committed_seq().unwrap().unwrap();
    std::fs::write(gate.with_extension("release"), b"release").unwrap();
    std::env::remove_var("FLAPJACK_HA_TEST_METADATA_EFFECT_GATE");
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        while !std::iter::once(&task).chain(later.iter()).all(|task| {
            manager
                .get_task(&task.id)
                .is_ok_and(|t| t.status == TaskStatus::Succeeded)
        }) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    manager.graceful_shutdown().await;
    assert!(reached);
    assert_eq!((held_tail, held_commit), (baseline + 1, baseline));
    assert!(finished);
    assert!(
        numbering_waited,
        "NUMBERING never positively entered the pending metadata reply"
    );
    assert_eq!(observed_task.as_deref(), Some(task.id.as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_numbering_panic_holds_and_joins_both_stages() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.current_seq();
    std::env::set_var("FLAPJACK_HA_TEST_PANIC_NUMBERING", "1");
    let task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({"objectID":"panic-numbering"})).unwrap()],
        )
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(2), async {
        while context.upload.held.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    std::env::remove_var("FLAPJACK_HA_TEST_PANIC_NUMBERING");
    let drained = manager.drain_all_write_queues().await;
    assert!(drained.is_err(), "panic drain must report failure");
    assert!(held, "NUMBERING panic did not hold the captured generation");
    assert_eq!(oplog.current_seq(), before);
    assert!(!matches!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Failed(_)
    ));
}

#[cfg(feature = "fault-injection")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_apply_panic_holds_and_joins_both_stages() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.current_seq();
    let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        "docs",
        Arc::new(|_| panic!("injected APPLY panic")),
    );
    let task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({"objectID":"panic-apply"})).unwrap()],
        )
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(2), async {
        while context.upload.held.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let rows = oplog.read_since(before).unwrap();
    let drained = manager.drain_all_write_queues().await;
    assert!(drained.is_err(), "panic drain must report failure");
    assert!(held, "APPLY panic did not hold the captured generation");
    assert_eq!(rows.len(), 1);
    assert!(!matches!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Failed(_)
    ));
}

#[test]
fn pipeline4_settings_metadata_refuses_non_user_provided_embedders_without_the_switch() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    std::fs::create_dir(&path).unwrap();
    let payload = serde_json::json!({"embedders":{"remote":{"source":"openAi","apiKey":"fake-test-only","model":"text-embedding-3-small"}}});
    let prepared = metadata::Plan::prepare(&path, "settings", &payload);
    assert!(
        prepared.is_err(),
        "HA settings admitted a provider embedder"
    );
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review_activation_holds_and_registration_refuses_provider_embedders() {
    let _credentials = super::tests::Credentials::local();
    let mut results = Vec::new();
    for registration in [false, true] {
        let server = wiremock::MockServer::start().await;
        super::tests::mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let settings: crate::index::settings::IndexSettings = serde_json::from_value(serde_json::json!({
            "embedders":{"remote":{"source":"openAi","apiKey":"fake-test-only","model":"text-embedding-3-small"}}
        })).unwrap();
        settings
            .save(root.path().join("docs/settings.json"))
            .unwrap();
        let mut cfg = super::tests::config(&server.uri());
        if registration {
            cfg.identities.clear();
        }
        let enabled = manager.enable_ha_log(cfg).await;
        let refused = if registration {
            enabled.unwrap();
            let log = manager.ha_log().unwrap();
            log.register_index(
                &manager,
                IndexRegistration {
                    tenant_id: "docs".into(),
                    identity: "unique-docs".into(),
                    bucket: "test".into(),
                    region: "us-east-1".into(),
                    prefix: String::new(),
                    snapshots: false,
                },
            )
            .await
            .is_err()
        } else if enabled.is_ok() {
            let log = manager.ha_log().unwrap();
            let state = log.status("docs").await.unwrap();
            state["state"] == "needs_rebuild" && log.admit("docs").is_err()
        } else {
            false // An index-local provider policy must not stop the engine.
        };
        manager.graceful_shutdown().await;
        results.push((registration, refused));
    }
    assert!(
        results.iter().all(|(_, refused)| *refused),
        "HA provider settings admitted: {results:?}"
    );
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_vector_save_error_holds_and_retains_tail_for_restart() {
    vector_save_error_holds_and_retains_tail(true, false).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_vector_save_error_holds_with_pipeline_off() {
    vector_save_error_holds_and_retains_tail(false, false).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_vector_publication_error_evicts_cache_before_restart() {
    vector_save_error_holds_and_retains_tail(true, true).await;
}

#[cfg(feature = "vector-search")]
async fn capture_vector_writer_fixture(
    path: &std::path::Path,
) -> (
    wiremock::MockServer,
    Arc<IndexManager>,
    Arc<HaLog>,
    Arc<crate::index::Index>,
) {
    capture_named_vector_writer_fixture(path, "docs").await
}

#[cfg(feature = "vector-search")]
async fn capture_named_vector_writer_fixture(
    path: &std::path::Path,
    tenant: &str,
) -> (
    wiremock::MockServer,
    Arc<IndexManager>,
    Arc<HaLog>,
    Arc<crate::index::Index>,
) {
    let (server, manager, log) = super::tests::capture_named_writer_fixture(path, tenant).await;
    let index = manager.get_or_load(tenant).unwrap();
    let configured = manager.admit_ha_metadata_action_wait(tenant, &index, metadata::MetadataAction {
        operation:"settings".into(), payload:serde_json::json!({"embedders":{"default":{"source":"userProvided","dimensions":3}}}), replay:None, client:None,
    }, None).await.unwrap();
    manager
        .wait_for_write_durable(&configured.id)
        .await
        .unwrap();
    manager
        .add_documents_durable(
            tenant,
            vec![Document::from_json(&serde_json::json!({
                "objectID":"vector-baseline", "_vectors":{"default":[1.,0.,0.]}
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
    (server, manager, log, index)
}

#[cfg(feature = "vector-search")]
fn persisted_vector_files(
    path: &std::path::Path,
) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), std::fs::read(entry.path()).unwrap())
        })
        .collect()
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_early_hold_does_not_sample_inflight_vector_files() {
    vector_save_error_fixture(false, false, true).await;
}

#[cfg(feature = "vector-search")]
async fn vector_save_error_holds_and_retains_tail(pipeline: bool, watermark: bool) {
    vector_save_error_fixture(pipeline, watermark, false).await;
}

#[cfg(feature = "vector-search")]
async fn vector_save_error_fixture(pipeline: bool, watermark: bool, early_hold: bool) {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    if !pipeline {
        std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    }
    let tenant_name = format!(
        "vector-fault-{}-{}-{}",
        u8::from(pipeline),
        u8::from(watermark),
        u8::from(early_hold)
    );
    let tenant = tenant_name.as_str();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log, index) =
        capture_named_vector_writer_fixture(root.path(), tenant).await;
    assert_eq!(log.config.pipeline_enabled(), pipeline);
    // Close the healthy fixture worker before installing a gate for its failed successor.
    manager.drain_all_write_queues().await.unwrap();
    let oplog = manager.get_existing_oplog(tenant).unwrap().unwrap();
    let baseline = oplog.committed_seq().unwrap().unwrap();
    let context = log.index_context(tenant).unwrap();
    let directory_fault = (!watermark).then(|| {
        crate::index::fail_next_directory_sync_for_test(&root.path().join(tenant).join("vectors"))
    });
    let watermark_fault = watermark.then(|| {
        fail_next_finalization_for_test(
            tenant,
            FinalizationFaultPoint::BeforeCommittedSeqPublication,
        )
    });
    let mut early = early_hold.then(|| {
        let captured = context.clone();
        native_phase_test_gate::NativePhaseGate::new(tenant, move || {
            captured.fail_pipeline("test: unrelated diagnostic hold before vector persistence");
        })
    });
    let early_hook = early.as_ref().map(|gate| {
        crate::index::write_queue::set_before_tantivy_commit_hook_for_test(tenant, gate.hook())
    });
    let mut closing = native_phase_test_gate::NativePhaseGate::new(tenant, || {});
    let close_hook =
        crate::index::write_queue::set_tenant_writer_close_hook_for_test(tenant, closing.hook());
    let task = manager
        .add_documents(
            tenant,
            vec![Document::from_json(&serde_json::json!({
                "objectID":"vector-tail", "_vectors":{"default":[0.,1.,0.]}
            }))
            .unwrap()],
        )
        .unwrap();
    if let Some(gate) = &mut early {
        assert!(
            gate.reached().await,
            "fixture missed the native pre-commit boundary"
        );
    }
    let held = wait_for_vector_failure_hold(&context).await;
    assert!(held, "failed vector persistence did not hold the writer");
    if let Some(gate) = &mut early {
        gate.release();
    }
    assert!(
        closing.reached().await,
        "failed worker did not reach its native-close boundary"
    );
    let committed = oplog.committed_seq().unwrap();
    let rows = oplog.read_since(baseline).unwrap();
    let status = manager.get_task(&task.id).unwrap().status;
    let fired = directory_fault
        .as_ref()
        .is_some_and(|fault| fault.was_triggered())
        || watermark_fault
            .as_ref()
            .is_some_and(|fault| fault.was_triggered());
    drop(directory_fault);
    drop(watermark_fault);
    let persisted = persisted_vector_files(&root.path().join(tenant).join("vectors"));
    closing.release();
    manager.graceful_shutdown().await;
    let retained_cache = manager.get_vector_index(tenant).is_some();

    assert_eq!(
        persisted_vector_files(&root.path().join(tenant).join("vectors")),
        persisted,
        "failure cleanup changed persisted vector files"
    );
    let following = manager.add_documents(
        tenant,
        vec![Document::from_json(&serde_json::json!({"objectID":"after-vector-fault"})).unwrap()],
    );
    drop(close_hook);
    drop(early_hook);
    let config = log.config.clone();
    drop(context);
    drop(index);
    drop(log);
    drop(manager);
    assert!(fired);
    assert!(held, "failed vector persistence did not hold the writer");
    assert_eq!(committed, Some(baseline));
    assert!(following.is_err());
    assert_eq!(rows.len(), 1);
    assert!(!matches!(status, TaskStatus::Failed(_)));
    assert_vector_fault_recovers(root.path(), config, tenant).await;
    assert!(
        !retained_cache,
        "failed HA worker retained a vector cache that may disagree with disk"
    );
}

#[cfg(feature = "vector-search")]
async fn wait_for_vector_failure_hold(context: &HaIndexContext) -> bool {
    tokio::time::timeout(Duration::from_secs(2), async {
        while context.upload.held.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

#[cfg(feature = "vector-search")]
async fn assert_vector_fault_recovers(root: &std::path::Path, config: HaLogConfig, tenant: &str) {
    let reopened = IndexManager::new(root);
    reopened.enable_ha_log(config).await.unwrap();
    reopened.get_or_load(tenant).unwrap();
    for id in ["vector-baseline", "vector-tail"] {
        assert!(reopened.get_document(tenant, id).unwrap().is_some());
    }
    assert_eq!(
        reopened
            .get_vector_index(tenant)
            .unwrap()
            .read()
            .unwrap()
            .len(),
        2
    );
    reopened.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_held_replay_has_no_admission_record_releases_gate_and_can_be_removed() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let source_root = tempfile::tempdir().unwrap();
    let (_server, writer, source_log) =
        super::tests::capture_writer_fixture(source_root.path()).await;
    let root = tempfile::tempdir().unwrap();
    let follower = IndexManager::new(root.path());
    follower.create_tenant("docs").unwrap();
    let mut config = source_log.config.clone();
    config.poll_interval = Duration::from_secs(3600);
    follower.enable_ha_log(config).await.unwrap();
    let log = Arc::clone(follower.ha_log().unwrap());
    let context = log.index_context("docs").unwrap();
    let gate = context.upload.apply_gate.lock().await;
    writer
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"replay-tail", "marker":"acknowledged"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let _fault = fail_next_finalization_for_test(
        "docs",
        FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit,
    );
    drop(gate);
    let followed = tokio::time::timeout(
        Duration::from_secs(5),
        roles::follow_once(&follower, context.config(), "docs", &context.upload),
    )
    .await;
    assert!(
        followed.is_ok(),
        "held replay retained its apply gate forever"
    );
    assert!(followed.unwrap().is_err());
    assert!(context.upload.held.lock().unwrap().is_some());
    let records = std::fs::read_dir(root.path().join("docs/write_admission"))
        .map(|entries| {
            entries
                .filter_map(std::result::Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .count()
        })
        .unwrap_or(0);
    let mut removed = false;
    let mut errors = Vec::new();
    for _ in 0..2 {
        match tokio::time::timeout(
            Duration::from_secs(5),
            log.perform_remove(&follower, &context),
        )
        .await
        {
            Ok(Ok(RemovalOutcome::Removed)) => {
                removed = true;
                break;
            }
            Ok(Err(error)) => errors.push(error.to_string()),
            _ => errors.push("removal did not complete".into()),
        }
    }
    writer.graceful_shutdown().await;
    follower.graceful_shutdown().await;
    assert_eq!(records, 0, "HaReplay wrote a redrivable admission record");
    assert!(
        removed,
        "joined held pipeline prevented local removal: {errors:?}"
    );
    assert!(!root.path().join("docs").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_replay_preparation_error_holds_instead_of_failing_a_numbered_remote_task() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let mut results = Vec::new();
    for metadata in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
        let context = log.index_context("docs").unwrap();
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        let before = oplog.current_seq();
        let (op_type, payload) = if metadata {
            (
                "settings",
                serde_json::json!({"embedders":{"remote":{
                    "source":"openAi", "apiKey":"fake-test-only", "model":"text-embedding-3-small"
                }}}),
            )
        } else {
            let oversized = "x".repeat(4 * 1024 * 1024);
            assert!(
                manager
                    .get_or_load("docs")
                    .unwrap()
                    .memory_budget()
                    .validate_document_size(oversized.len())
                    .is_err(),
                "the fault body must exceed the actual document budget"
            );
            (
                "upsert",
                serde_json::json!({"objectID":"cannot-convert", "body":{
                    "objectID":"cannot-convert", "oversized":oversized
                }}),
            )
        };
        let row = OpLogEntry {
            seq: before + 1,
            timestamp_ms: 1,
            node_id: "remote".into(),
            tenant_id: "docs".into(),
            op_type: op_type.into(),
            payload,
        };
        let replayed = tokio::time::timeout(
            Duration::from_secs(5),
            manager.replay_ha_entries("docs", &[row]),
        )
        .await;
        let outcome = match replayed {
            Ok(Ok(())) => "unexpected success".to_string(),
            Ok(Err(error)) => format!("error: {error}"),
            Err(_) => "timeout".to_string(),
        };
        let held = context.upload.held.lock().unwrap().is_some();
        let failed = manager
            .tenant_tasks_snapshot_for_test("docs")
            .iter()
            .any(|task| matches!(task.status, TaskStatus::Failed(_)));
        let tail = oplog.current_seq();
        manager.graceful_shutdown().await;
        results.push((metadata, outcome, held, failed, before, tail));
    }
    for (metadata, outcome, held, failed, before, tail) in results {
        assert!(
            outcome.starts_with("error:"),
            "metadata={metadata}, outcome={outcome}, held={held}, failed={failed}"
        );
        assert!(held, "metadata={metadata}: a source-numbered row was treated as a new invalid client operation, {outcome}");
        assert!(
            !failed,
            "metadata={metadata}: a numbered replay task became Failed"
        );
        assert_eq!(tail, before);
    }
}

fn stop_before_apply_panic(context: HaIndexContext) -> Arc<dyn Fn(&str) + Send + Sync> {
    Arc::new(move |_| {
        // Retirement stops admission before joining workers. Fail afterwards.
        context.upload.stopped.store(true, Ordering::Release);
        context.upload.stop_wake.notify_one();
        panic!("injected APPLY panic after retirement stopped admission");
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_apply_failure_after_retirement_stop_holds_and_releases_joined_handle() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.current_seq();
    let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        "docs",
        stop_before_apply_panic(context.clone()),
    );
    let task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(
                &serde_json::json!({"objectID":"retirement-tail","marker":"whole"}),
            )
            .unwrap()],
        )
        .unwrap();
    let first =
        tokio::time::timeout(Duration::from_secs(5), manager.drain_all_write_queues()).await;
    let second =
        tokio::time::timeout(Duration::from_secs(5), manager.drain_all_write_queues()).await;
    let held = context.pipeline_check().is_err();
    let rows = oplog.read_since(baseline).unwrap();
    let status = manager.get_task(&task.id).unwrap().status;
    manager.graceful_shutdown().await;
    assert!(
        context.stopped(),
        "fault must follow retirement's admission stop"
    );
    assert!(
        matches!(first, Ok(Err(_))),
        "first drain must retain its failure: {first:?}"
    );
    assert!(
        held,
        "a stopped captured generation suppressed its APPLY failure"
    );
    assert!(
        matches!(second, Ok(Ok(()))),
        "joined failed handle poisoned the retry: {second:?}"
    );
    assert!(!matches!(status, TaskStatus::Failed(_)));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].payload["objectID"], "retirement-tail");
}

struct LateSourceApplyGate {
    path: std::path::PathBuf,
    previous: Option<std::ffi::OsString>,
}

impl LateSourceApplyGate {
    fn arm(root: &std::path::Path) -> Self {
        let path = root.join("late-source-apply");
        std::fs::write(path.with_extension("armed"), b"armed").unwrap();
        let previous = std::env::var_os("FLAPJACK_HA_TEST_APPLY_GATE");
        std::env::set_var("FLAPJACK_HA_TEST_APPLY_GATE", &path);
        Self { path, previous }
    }
    async fn release_after_durability_ack(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.path.with_extension("reached").exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("source APPLY never reached the held pre-commit boundary");
        std::fs::write(self.path.with_extension("release"), b"release").unwrap();
    }
}

impl Drop for LateSourceApplyGate {
    fn drop(&mut self) {
        let _ = std::fs::write(self.path.with_extension("release"), b"release");
        match self.previous.take() {
            Some(value) => std::env::set_var("FLAPJACK_HA_TEST_APPLY_GATE", value),
            None => std::env::remove_var("FLAPJACK_HA_TEST_APPLY_GATE"),
        }
    }
}

async fn assert_replay_failure_after_retirement_stop(late_source: bool) {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let source_root = tempfile::tempdir().unwrap();
    let (_server, writer, source_log) =
        super::tests::capture_writer_fixture(source_root.path()).await;
    let root = tempfile::tempdir().unwrap();
    let follower = IndexManager::new(root.path());
    follower.create_tenant("docs").unwrap();
    let mut config = source_log.config.clone();
    config.poll_interval = Duration::from_secs(3600);
    follower.enable_ha_log(config).await.unwrap();
    let log = Arc::clone(follower.ha_log().unwrap());
    let context = log.index_context("docs").unwrap();
    let gate = context.upload.apply_gate.lock().await;
    let late_source_gate = late_source.then(|| LateSourceApplyGate::arm(source_root.path()));
    writer
        .add_documents_durable(
            "docs",
            vec![Document::from_json(
                &serde_json::json!({"objectID":"retirement-replay-tail","marker":"acknowledged"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    if let Some(gate) = &late_source_gate {
        let source_context = source_log.index_context("docs").unwrap();
        assert!(
            source_context.upload.applied.load(Ordering::Acquire)
                < writer.get_oplog("docs").unwrap().current_seq(),
            "control must receive durability ACK before source APPLY"
        );
        gate.release_after_durability_ack().await;
    }
    // Durability can precede source APPLY. The fault hook is keyed by docs
    // on both engines, so join SOURCE before installing the follower fault.
    tokio::time::timeout(Duration::from_secs(5), writer.drain_all_write_queues())
        .await
        .expect("source APPLY did not settle before follower fault")
        .unwrap();
    let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        "docs",
        stop_before_apply_panic(context.clone()),
    );
    drop(gate);
    let followed = tokio::time::timeout(
        Duration::from_secs(5),
        roles::follow_once(&follower, context.config(), "docs", &context.upload),
    )
    .await;
    let gate_released = context.upload.apply_gate.try_lock().is_ok();
    let held = context.pipeline_check().is_err();
    let failed = follower
        .tenant_tasks_snapshot_for_test("docs")
        .iter()
        .any(|task| matches!(task.status, TaskStatus::Failed(_)));
    let first =
        tokio::time::timeout(Duration::from_secs(5), follower.drain_all_write_queues()).await;
    let second =
        tokio::time::timeout(Duration::from_secs(5), follower.drain_all_write_queues()).await;
    let source_healthy = source_log
        .index_context("docs")
        .unwrap()
        .pipeline_check()
        .is_ok();
    writer.graceful_shutdown().await;
    follower.graceful_shutdown().await;
    assert!(
        source_healthy,
        "follower fault reached the source APPLY owner"
    );
    assert!(
        context.stopped(),
        "fault must follow retirement's admission stop"
    );
    assert!(
        matches!(followed, Ok(Err(_))),
        "stopped replay waiter did not exit: {followed:?}"
    );
    assert!(
        held,
        "retirement suppressed the follower's captured-generation hold"
    );
    assert!(gate_released, "held replay retained the removal gate");
    assert!(!failed);
    assert!(
        matches!(first, Ok(Err(_))),
        "drain lost the APPLY error: {first:?}"
    );
    assert!(
        matches!(second, Ok(Ok(()))),
        "joined replay owner poisoned the retry: {second:?}"
    );
}

pub(super) async fn stop_remote_workers(context: &HaIndexContext) {
    let handles: Vec<_> = context.upload.workers.lock().unwrap().drain(..).collect();
    for handle in &handles {
        handle.abort();
    }
    for handle in handles {
        let _ = handle.await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_replay_failure_after_retirement_stop_releases_waiter_and_apply_gate() {
    assert_replay_failure_after_retirement_stop(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_replay_failure_after_retirement_stop_late_source_cannot_steal_follower_fault() {
    assert_replay_failure_after_retirement_stop(true).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review_off_follower_vector_failure_holds_returns_and_removes() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    let source_root = tempfile::tempdir().unwrap();
    let (_server, writer, source_log) =
        super::tests::capture_writer_fixture(source_root.path()).await;
    let index = writer.get_or_load("docs").unwrap();
    let configured = writer.admit_ha_metadata_action_wait("docs", &index, metadata::MetadataAction {
        operation:"settings".into(), payload:serde_json::json!({"embedders":{"default":{"source":"userProvided","dimensions":3}}}), replay:None, client:None,
    }, None).await.unwrap();
    writer.wait_for_write_durable(&configured.id).await.unwrap();
    writer
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"vector-baseline", "_vectors":{"default":[1.,0.,0.]}
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let follower = IndexManager::new(root.path());
    follower.create_tenant("docs").unwrap();
    let mut config = source_log.config.clone();
    config.poll_interval = Duration::from_secs(3600);
    follower.enable_ha_log(config).await.unwrap();
    let log = Arc::clone(follower.ha_log().unwrap());
    let context = log.index_context("docs").unwrap();
    stop_remote_workers(&context).await;
    let oplog = follower.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.committed_seq().unwrap();
    let fault = crate::index::fail_next_directory_sync_for_test(&root.path().join("docs/vectors"));
    writer
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"vector-tail", "_vectors":{"default":[0.,1.,0.]}
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let followed = tokio::time::timeout(
        Duration::from_secs(3),
        roles::follow_once(&follower, context.config(), "docs", &context.upload),
    )
    .await;
    let fired = fault.was_triggered();
    let held = context.upload.held.lock().unwrap().is_some();
    let state = log.status("docs").await.unwrap()["state"].clone();
    let gate_released = context.upload.apply_gate.try_lock().is_ok();
    let committed = oplog.committed_seq().unwrap();
    drop(fault);
    let removed = if held {
        matches!(
            tokio::time::timeout(
                Duration::from_secs(3),
                log.perform_remove(&follower, &context)
            )
            .await,
            Ok(Ok(RemovalOutcome::Removed))
        )
    } else {
        false
    };
    writer.graceful_shutdown().await;
    follower.graceful_shutdown().await;
    assert!(fired, "the follower must reach the vector-save fault");
    assert!(
        matches!(followed, Ok(Err(_))),
        "off follower replay silently waited: {followed:?}"
    );
    assert!(held, "off follower did not expose its vector failure");
    assert_eq!(state, "needs_rebuild");
    assert!(gate_released, "off follower retained its apply gate");
    assert_eq!(
        committed, before,
        "failed vector persistence advanced the watermark"
    );
    assert!(removed, "the held off follower could not be removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review_append_read_bound_does_not_grow_with_retained_history() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let mut measured = Vec::new();
    for count in [16, 4096] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
        let context = log.index_context("docs").unwrap();
        stop_remote_workers(&context).await;
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        let guard = oplog.acquire_snapshot().await.unwrap();
        // Deletes of a never-existing ID have no index effect. Certify that
        // synthetic retained history before measuring one new real operation.
        oplog
            .append_task_group(vec![(
                "retained".into(),
                (0..count)
                    .map(|_| {
                        OpLogOperation::local(
                            "delete",
                            serde_json::json!({
                                "objectID":"never-existed", "padding":"x".repeat(16 * 1024)
                            }),
                        )
                    })
                    .collect(),
            )])
            .unwrap();
        crate::index::oplog::write_committed_seq(
            &manager.base_path.join("docs"),
            oplog.current_seq(),
        )
        .unwrap();
        drop(guard);
        oplog.take_read_segments();
        let task = manager
            .add_documents(
                "docs",
                vec![Document::from_json(&serde_json::json!({
                    "objectID":"tail", "marker":"fresh"
                }))
                .unwrap()],
            )
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), async {
            while manager.get_task(&task.id).unwrap().status != TaskStatus::Succeeded {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        let reads = oplog.take_read_segments();
        let seed = manager.get_document("docs", "seed").unwrap();
        manager.graceful_shutdown().await;
        assert!(completed);
        assert!(seed.is_some(), "the acknowledged seed disappeared");
        measured.push((count, reads));
    }
    assert!(
        measured.iter().all(|(_, reads)| *reads <= 1),
        "per-append reads exceeded one new segment as retained history grew: {measured:?}"
    );
}

struct NativeLockBudget(Option<std::ffi::OsString>);
impl NativeLockBudget {
    fn new(value: &str) -> Self {
        let old = std::env::var_os("FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS");
        std::env::set_var("FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS", value);
        Self(old)
    }
}
impl Drop for NativeLockBudget {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => {
                std::env::set_var("FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS", value)
            }
            None => std::env::remove_var("FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review_busy_native_lock_has_a_bound_and_can_be_removed() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let _budget = NativeLockBudget::new("100");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let external = index.writer_with_size(15_000_000).unwrap();
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.current_seq();
    let task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"busy-tail", "marker":"not-acknowledged"
            }))
            .unwrap()],
        )
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(2), async {
        while context.upload.held.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let tail = oplog.current_seq();
    let committed = oplog.committed_seq().unwrap();
    let failed = matches!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Failed(_)
    );
    drop(external);
    let removed = if held {
        matches!(
            tokio::time::timeout(
                Duration::from_secs(3),
                log.perform_remove(&manager, &context)
            )
            .await,
            Ok(Ok(RemovalOutcome::Removed))
        )
    } else {
        false
    };
    manager.graceful_shutdown().await;
    assert!(
        held,
        "native index lock contention never reached its hold bound"
    );
    assert_eq!(tail, before + 1);
    assert_eq!(committed, Some(before));
    assert!(!failed, "a numbered task was retracted as Failed");
    assert!(removed, "bounded native lock failure prevented removal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review_busy_native_lock_observes_drain_cancellation() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let _budget = NativeLockBudget::new("60000");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let external = index.writer_with_size(15_000_000).unwrap();
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.current_seq();
    manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"cancelled-lock-tail"
            }))
            .unwrap()],
        )
        .unwrap();
    let numbered = tokio::time::timeout(Duration::from_secs(2), async {
        while oplog.current_seq() == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // A graceful channel drain alone does not cancel an admitted operation.
    // Request cancellation on this exact owned handle while LockBusy persists.
    manager.write_task_handles.get("docs").unwrap().abort();
    let drained =
        tokio::time::timeout(Duration::from_secs(2), manager.drain_all_write_queues()).await;
    let held = context.upload.held.lock().unwrap().is_some();
    drop(external);
    manager.graceful_shutdown().await;
    assert!(numbered);
    assert!(
        matches!(drained, Ok(Err(_))),
        "busy native lock ignored cancellation: {drained:?}"
    );
    assert!(held, "cancelled numbered work did not hold its generation");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_global_writer_capacity_wait_is_not_a_native_lock_deadline() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let _budget = NativeLockBudget::new("50");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let budget = index.memory_budget();
    let holders: Vec<_> = (0..budget.max_concurrent_writers())
        .map(|_| budget.acquire_writer().unwrap())
        .collect();
    let context = log.index_context("docs").unwrap();
    let observation = root.path().join("global-capacity-wait");
    std::fs::write(
        observation.with_extension("index-path"),
        root.path().join("docs").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    let _observation =
        QueueEnvironment::set("FLAPJACK_HA_TEST_GLOBAL_WRITER_WAIT_GATE", &observation);
    let before = budget.writer_waiter_registration_count();
    let task = manager
        .add_documents(
            "docs",
            vec![
                Document::from_json(&serde_json::json!({"objectID":"after-global-capacity"}))
                    .unwrap(),
            ],
        )
        .unwrap();
    let waiting = tokio::time::timeout(Duration::from_secs(2), async {
        while budget.writer_waiter_registration_count() == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // Observe a real capacity retry after four native-lock budgets, rather
    // than inferring continued waiting from an unscheduled worker's silence.
    let retried_past_budget = tokio::time::timeout(Duration::from_secs(2), async {
        while !observation.with_extension("reached").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let held = context.pipeline_check().is_err();
    let status = manager.get_task(&task.id).unwrap().status;
    drop(holders);
    let settled = tokio::time::timeout(
        Duration::from_secs(5),
        manager.wait_for_write_durable(&task.id),
    )
    .await;
    manager.graceful_shutdown().await;
    assert!(waiting, "APPLY never registered its real global-slot wait");
    assert!(
        retried_past_budget,
        "APPLY never retried real global capacity beyond the native-lock budget"
    );
    assert!(!held, "global capacity alone held the index");
    assert!(matches!(
        status,
        TaskStatus::Enqueued | TaskStatus::Processing
    ));
    assert!(
        matches!(settled, Ok(Ok(()))),
        "released capacity failed the write: {settled:?}"
    );
}

struct QueueEnvironment {
    name: &'static str,
    previous: Option<std::ffi::OsString>,
}
impl QueueEnvironment {
    fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(name);
        std::env::set_var(name, value);
        Self { name, previous }
    }
}
impl Drop for QueueEnvironment {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.name, value),
            None => std::env::remove_var(self.name),
        }
    }
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review_off_final_flush_vector_failure_certifies_close_and_removes() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let index = manager.get_or_load("docs").unwrap();
    let configured = manager.admit_ha_metadata_action_wait("docs", &index, metadata::MetadataAction {
        operation:"settings".into(), payload:serde_json::json!({"embedders":{"default":{"source":"userProvided","dimensions":3}}}), replay:None, client:None,
    }, None).await.unwrap();
    manager
        .wait_for_write_durable(&configured.id)
        .await
        .unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.committed_seq().unwrap();
    let gate = root.path().join("received");
    let _gate = QueueEnvironment::set("FLAPJACK_HA_TEST_DOCUMENT_GATE", &gate);
    let _batch = QueueEnvironment::set("FLAPJACK_WRITE_QUEUE_BATCH_SIZE", "1000000");
    let fault = crate::index::fail_next_directory_sync_for_test(&root.path().join("docs/vectors"));
    let task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"final-flush-tail", "_vectors":{"default":[0.,1.,0.]}
            }))
            .unwrap()],
        )
        .unwrap();
    let reached = tokio::time::timeout(Duration::from_secs(2), async {
        while !gate.with_extension("reached").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let owner = manager
        .write_task_handles
        .get("docs")
        .unwrap()
        .value()
        .clone();
    let draining_manager = Arc::clone(&manager);
    let draining = tokio::spawn(async move { draining_manager.drain_all_write_queues().await });
    let sender_closed = tokio::time::timeout(Duration::from_secs(2), async {
        while manager.write_queues.contains_key("docs") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // Resetting the clock after this pause and closing the only sender forces
    // the pending operation through ChannelClosed, never the timer flush.
    std::fs::write(gate.with_extension("release"), b"continue").unwrap();
    let drained = tokio::time::timeout(Duration::from_secs(3), draining).await;
    let fired = fault.was_triggered();
    drop(fault);
    let held = context.pipeline_check().is_err();
    let certified = owner.closed_ha_pipeline_generation();
    let committed = oplog.committed_seq().unwrap();
    let failed = matches!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Failed(_)
    );
    let removed = if held {
        matches!(
            tokio::time::timeout(
                Duration::from_secs(3),
                log.perform_remove(&manager, &context)
            )
            .await,
            Ok(Ok(RemovalOutcome::Removed))
        )
    } else {
        false
    };
    manager.graceful_shutdown().await;
    assert!(
        reached && sender_closed,
        "fixture missed the owned final-flush boundary"
    );
    assert!(fired);
    assert!(
        matches!(drained, Ok(Ok(Err(_)))),
        "first drain must retain the failure: {drained:?}"
    );
    assert!(held && !failed);
    assert_eq!(committed, before);
    assert_eq!(
        certified,
        Some(context.generation()),
        "successful final native close was not certified"
    );
    assert!(removed, "completed final-flush owner blocked local removal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review3_corrupt_settings_hold_only_the_affected_index() {
    let _credentials = super::tests::Credentials::local();
    for unreadable in [false, true] {
        let server = wiremock::MockServer::start().await;
        super::tests::mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        manager.create_tenant("healthy").unwrap();
        let settings = root.path().join("docs/settings.json");
        if unreadable {
            std::fs::remove_file(&settings).unwrap();
            std::fs::create_dir(&settings).unwrap();
        } else {
            std::fs::write(&settings, b"{").unwrap();
        }
        let mut cfg = super::tests::config(&server.uri());
        // This fixture now publishes real healthy writes, using the existing
        // capture_writer_fixture's normal I/O/confirmation budgets. Its faults
        // are malformed files, not deadline injection.
        cfg.io_timeout = Duration::from_secs(2);
        cfg.ack_timeout = Duration::from_secs(5);
        cfg.identities
            .insert("healthy".into(), "unique-healthy".into());
        let enabled = manager.enable_ha_log(cfg).await;
        let started = enabled.is_ok();
        let held = if started {
            let log = manager.ha_log().unwrap();
            log.status("docs").await.unwrap()["state"] == "needs_rebuild"
                && log.admit("docs").is_err()
        } else {
            false
        };
        let healthy = if started {
            let log = manager.ha_log().unwrap();
            assert!(log.promote(&manager, "healthy", 1).await.unwrap());
            for value in ["before", "after"] {
                manager
                    .add_documents_durable(
                        "healthy",
                        vec![Document::from_json(&serde_json::json!({
                            "objectID":value, "marker":"healthy"
                        }))
                        .unwrap()],
                    )
                    .await
                    .unwrap();
                let document = manager.get_document("healthy", value).unwrap().unwrap();
                assert_eq!(document.to_json()["marker"], "healthy");
            }
            log.status("docs").await.unwrap()["state"] == "needs_rebuild"
        } else {
            false
        };
        manager.graceful_shutdown().await;
        assert!(healthy, "the other index could not keep reading/writing");
        assert!(
            started && held,
            "settings unreadable={unreadable}: startup={enabled:?}, held={held}"
        );
    }
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_review3_delete_saves_vectors_after_embedders_removed() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::tests::capture_writer_fixture(root.path()).await;
    let index = manager.get_or_load("docs").unwrap();
    for embedders in [
        serde_json::json!({"default":{"source":"userProvided","dimensions":3}}),
        serde_json::json!({}),
    ] {
        let configured = manager
            .admit_ha_metadata_action_wait(
                "docs",
                &index,
                metadata::MetadataAction {
                    operation: "settings".into(),
                    payload: serde_json::json!({"embedders":embedders}),
                    replay: None,
                    client: None,
                },
                None,
            )
            .await
            .unwrap();
        manager
            .wait_for_write_durable(&configured.id)
            .await
            .unwrap();
        if !embedders.as_object().unwrap().is_empty() {
            manager
                .add_documents_durable(
                    "docs",
                    vec![Document::from_json(&serde_json::json!({
                        "objectID":"deleted-vector", "_vectors":{"default":[1.,0.,0.]}
                    }))
                    .unwrap()],
                )
                .await
                .unwrap();
            let stored = crate::vector::index::VectorIndex::load(
                &root.path().join("docs/vectors"),
                usearch::ffi::MetricKind::Cos,
            )
            .unwrap();
            assert!(stored.get("deleted-vector").unwrap().is_some());
        }
    }
    assert!(manager
        .get_settings("docs")
        .unwrap()
        .embedders
        .as_ref()
        .is_none_or(|e| e.is_empty()));
    manager
        .delete_documents_durable("docs", vec!["deleted-vector".into()])
        .await
        .unwrap();
    manager.graceful_shutdown().await;
    let reopened = crate::vector::index::VectorIndex::load(
        &root.path().join("docs/vectors"),
        usearch::ffi::MetricKind::Cos,
    )
    .unwrap();
    assert!(
        reopened.get("deleted-vector").unwrap().is_none(),
        "deleted vector reappeared when reopening the persisted vector index"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn startup_review_poisoned_hold_is_a_retryable_read_refusal() {
    let _credentials = super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    context.fail("held before request");
    let poisoned = context.clone();
    assert!(std::thread::spawn(move || {
        let _held = poisoned.upload.held.lock().unwrap();
        panic!("poison held-state fixture");
    })
    .join()
    .is_err());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manager.try_get_settings("docs")
    }));
    context.upload.held.clear_poison();
    manager.graceful_shutdown().await;
    assert!(
        matches!(result, Ok(Err(FlapjackError::IndexPaused(_)))),
        "poisoned hold escaped request refusal: {result:?}"
    );
}

fn assert_snapshot_cancellation_drain(
    metadata: bool,
    drained: &std::result::Result<Result<()>, tokio::time::error::Elapsed>,
    context: &HaIndexContext,
    oplog: &crate::index::oplog::OpLog,
) {
    if metadata {
        assert!(
            matches!(drained, Ok(Ok(()))),
            "known-no-row cancellation must finish cleanly before snapshot release: {drained:?}"
        );
        assert!(
            context.pipeline_check().is_ok(),
            "settled no-row task held its generation"
        );
        assert!(
            !oplog.recovery_required(),
            "no-row cancellation required recovery"
        );
    } else {
        assert!(
            matches!(drained, Ok(Err(_))),
            "cancelled numbered rows must retain their error before snapshot release: {drained:?}"
        );
    }
}

async fn cancellation_during_snapshot_finalization(metadata: bool) {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.committed_seq().unwrap().unwrap();
    let acknowledged = oplog.read_since(0).unwrap()[0].clone();
    let permit = oplog.acquire_snapshot().await.unwrap();
    crate::index::write_queue::clear_writer_lifecycle_test_events_for_tenant("docs");
    let (task, phase) = if metadata {
        let index = manager.get_or_load("docs").unwrap();
        let task = manager
            .admit_ha_metadata_action_wait(
                "docs",
                &index,
                metadata::MetadataAction {
                    operation: "settings".into(),
                    payload: serde_json::json!({"searchableAttributes":["title"]}),
                    replay: None,
                    client: None,
                },
                None,
            )
            .await
            .unwrap();
        (task, "ha_metadata_append_wait")
    } else {
        let task = manager
            .add_documents(
                "docs",
                vec![Document::from_json(&serde_json::json!({
                    "objectID":"cancelled-before-finalization", "marker":"retained-numbered-row"
                }))
                .unwrap()],
            )
            .unwrap();
        (task, "ha_finalization_wait")
    };
    let reached = tokio::time::timeout(Duration::from_secs(2), async {
        while !crate::index::write_queue::writer_lifecycle_test_events("docs")
            .iter()
            .any(|event| event.phase == phase)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let handle = manager
        .write_task_handles
        .get("docs")
        .unwrap()
        .value()
        .clone();
    handle.abort();
    let drained =
        tokio::time::timeout(Duration::from_secs(2), manager.drain_all_write_queues()).await;
    let closed = handle.closed_ha_pipeline_generation();
    let committed = oplog.committed_seq().unwrap().unwrap();
    let retained = oplog.read_since(0).unwrap();
    let metadata_status = manager.get_task(&task.id).unwrap().status;
    let admission_retained =
        crate::index::write_queue::admission::WriteAdmissionStore::open(root.path(), "docs")
            .unwrap()
            .load_records()
            .unwrap()
            .iter()
            .any(|record| record.task_id == task.id);
    drop(permit);
    manager.graceful_shutdown().await;
    assert!(
        reached,
        "APPLY did not reach the actual held finalization permit"
    );
    assert_snapshot_cancellation_drain(metadata, &drained, &context, &oplog);
    assert_eq!(
        closed,
        Some(context.generation()),
        "both stages and writer close were not certified"
    );
    assert_eq!(
        committed, baseline,
        "unapplied rows advanced the commit watermark"
    );
    assert_eq!(
        retained[0].payload, acknowledged.payload,
        "accepted seed changed"
    );
    if metadata {
        assert!(
            matches!(metadata_status, TaskStatus::Failed(_)),
            "metadata known not appended must fail, not remain uncertain: {metadata_status:?}"
        );
        assert!(
            !admission_retained,
            "known-no-row metadata retained its admission"
        );
        assert_eq!(
            retained.len(),
            1,
            "cancelled metadata appended before obtaining finalization"
        );
    } else {
        assert!(retained
            .iter()
            .any(|row| row.payload["objectID"] == "cancelled-before-finalization"));
        // A process restart ends these workers before another manager can open its journal.
        stop_remote_workers(&context).await;
        let config = log.config.clone();
        let old_manager = Arc::downgrade(&manager);
        let old_log = Arc::downgrade(&log);
        let old_index = Arc::downgrade(manager.loaded.get("docs").unwrap().value());
        drop(handle);
        drop(context);
        drop(oplog);
        drop(log);
        drop(manager);
        let old_owners_before_reopen = (
            old_manager.strong_count(),
            old_log.strong_count(),
            old_index.strong_count(),
        );
        let reopened = IndexManager::new(root.path());
        reopened.enable_ha_log(config).await.unwrap();
        reopened.get_or_load("docs").unwrap_or_else(|error| {
            let context = reopened.ha_log().unwrap().index_context("docs").unwrap();
            let held = context
                .upload
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let health = reopened.check_ha_read_health("docs");
            let loaded = reopened.loaded.contains_key("docs");
            let policy = reopened.ha_replica_primary_for_catalog("docs");
            let refusal_path = if health.is_err() {
                "check_ha_read_health"
            } else if !loaded && policy.is_err() {
                "ha_replica_primary/ha_policy_error"
            } else {
                "later load path (health and policy currently pass)"
            };
            panic!(
                "cancelled APPLY reopen failed: {error:?}; refusal_path={refusal_path}; \
                 held={held:?}; stopped={}; retired={}; ready={}; loaded={loaded}; \
                 health={health:?}; policy={policy:?}; \
                 old_owners_before_reopen(manager,log,index)={old_owners_before_reopen:?}; \
                 old_owners_at_failure(manager,log,index)={:?}",
                context.stopped(),
                context.upload.retired.load(Ordering::Acquire),
                context.upload.ready.load(Ordering::Acquire),
                (
                    old_manager.strong_count(),
                    old_log.strong_count(),
                    old_index.strong_count()
                ),
            );
        });
        let seed = acknowledged.payload["objectID"].as_str().unwrap();
        assert!(
            reopened.get_document("docs", seed).unwrap().is_some(),
            "accepted seed was lost across cancellation recovery"
        );
        assert_eq!(
            reopened
                .get_document("docs", "cancelled-before-finalization")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "retained-numbered-row"
        );
        reopened.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_wait_cancel_apply_before_snapshot_permit_release() {
    cancellation_during_snapshot_finalization(false).await;
}

// Keep the object store alive in the parent while the entire writer process exits.
// The second child cannot inherit an old uploader or any native writer owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_wait_cancel_apply_across_process_restart() {
    const PHASE: &str = "FLAPJACK_TEST_CANCEL_REOPEN_PHASE";
    const ROOT: &str = "FLAPJACK_TEST_CANCEL_REOPEN_ROOT";
    const ENDPOINT: &str = "FLAPJACK_TEST_CANCEL_REOPEN_ENDPOINT";
    const NAME: &str =
        "index::ha_log::pipeline_tests::pipeline_wait_cancel_apply_across_process_restart";
    if let Ok(phase) = std::env::var(PHASE) {
        let _credentials = super::tests::Credentials::local();
        let _pipeline = PipelineOn::new();
        let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
        let manager = IndexManager::new(&root);
        let mut config = super::tests::config(&std::env::var(ENDPOINT).unwrap());
        config.io_timeout = Duration::from_secs(2);
        config.ack_timeout = Duration::from_secs(5);
        config.pipeline = true;
        match phase.as_str() {
            "cancel" => {
                manager.create_tenant("docs").unwrap();
                manager.enable_ha_log(config).await.unwrap();
                let log = manager.ha_log().unwrap();
                assert!(log.promote(&manager, "docs", 1).await.unwrap());
                manager
                    .add_documents_durable(
                        "docs",
                        vec![Document::from_json(
                            &serde_json::json!({"objectID":"seed","marker":"kept"}),
                        )
                        .unwrap()],
                    )
                    .await
                    .unwrap();
                assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
                let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
                let baseline = oplog.committed_seq().unwrap().unwrap();
                let permit = oplog.acquire_snapshot().await.unwrap();
                crate::index::write_queue::clear_writer_lifecycle_test_events_for_tenant("docs");
                manager.add_documents("docs", vec![Document::from_json(
                    &serde_json::json!({"objectID":"cancelled-before-finalization", "marker":"retained-numbered-row"}),
                ).unwrap()]).unwrap();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !crate::index::write_queue::writer_lifecycle_test_events("docs")
                        .iter()
                        .any(|event| event.phase == "ha_finalization_wait")
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("APPLY did not reach the held finalization permit");
                let handle = manager
                    .write_task_handles
                    .get("docs")
                    .unwrap()
                    .value()
                    .clone();
                handle.abort();
                let drained =
                    tokio::time::timeout(Duration::from_secs(2), manager.drain_all_write_queues())
                        .await;
                assert!(matches!(drained, Ok(Err(_))), "{drained:?}");
                assert_eq!(
                    handle.closed_ha_pipeline_generation(),
                    Some(log.index_context("docs").unwrap().generation())
                );
                assert_eq!(oplog.committed_seq().unwrap().unwrap(), baseline);
                assert!(oplog
                    .read_since(0)
                    .unwrap()
                    .iter()
                    .any(|row| row.payload["objectID"] == "cancelled-before-finalization"));
                drop(permit);
                manager.graceful_shutdown().await;
            }
            "reopen" => {
                manager.enable_ha_log(config).await.unwrap();
                let status = manager.ha_log().unwrap().status("docs").await.unwrap();
                manager.get_or_load("docs").unwrap_or_else(|error| {
                    panic!("fresh-process reopen refused: {error:?}; status={status}")
                });
                assert_eq!(
                    manager
                        .get_document("docs", "seed")
                        .unwrap()
                        .unwrap()
                        .to_json()["marker"],
                    "kept"
                );
                assert_eq!(
                    manager
                        .get_document("docs", "cancelled-before-finalization")
                        .unwrap()
                        .unwrap()
                        .to_json()["marker"],
                    "retained-numbered-row"
                );
                manager
                    .add_documents_durable(
                        "docs",
                        vec![Document::from_json(
                            &serde_json::json!({"objectID":"after-process-restart"}),
                        )
                        .unwrap()],
                    )
                    .await
                    .unwrap();
                // Pipeline acknowledgement certifies the log before local APPLY finishes.
                assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
                assert!(manager
                    .get_document("docs", "after-process-restart")
                    .unwrap()
                    .is_some());
                manager.graceful_shutdown().await;
            }
            other => panic!("unknown child phase: {other}"),
        }
        return;
    }
    let server = wiremock::MockServer::start().await;
    super::tests::mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    for phase in ["cancel", "reopen"] {
        let executable = std::env::current_exe().unwrap();
        let path = root.path().to_owned();
        let endpoint = server.uri();
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new(executable)
                .args(["--exact", NAME, "--nocapture"])
                .env(PHASE, phase)
                .env(ROOT, path)
                .env(ENDPOINT, endpoint)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "{phase} child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_wait_cancel_metadata_append_before_snapshot_permit_release() {
    cancellation_during_snapshot_finalization(true).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_replace_vector_publication_error_evicts_cache() {
    replacement_vector_cache_failure(true).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_replace_vector_publication_error_evicts_cache_off() {
    replacement_vector_cache_failure(false).await;
}

#[cfg(feature = "vector-search")]
async fn replacement_vector_cache_failure(pipeline: bool) {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    if !pipeline {
        std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    }
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log, index) = capture_vector_writer_fixture(root.path()).await;
    assert_eq!(log.config.pipeline_enabled(), pipeline);
    let stage = super::replace_stage::Stage {
        id: "cache-publication".into(),
        part: 0,
        records: vec![
            serde_json::json!({"objectID":"replacement","marker":"complete","_vectors":{"default":[0.,1.,0.]}}),
        ],
        vectors: vec![None],
    };
    let staged = manager
        .admit_ha_metadata_action_wait(
            "docs",
            &index,
            metadata::MetadataAction {
                operation: "replace_stage_vectors".into(),
                payload: serde_json::to_value(stage).unwrap(),
                replay: None,
                client: None,
            },
            None,
        )
        .await
        .unwrap();
    manager.wait_for_write_durable(&staged.id).await.unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let baseline = oplog.committed_seq().unwrap();
    let context = log.index_context("docs").unwrap();
    let gate = root.path().join("replace-cache");
    std::fs::write(gate.with_extension("armed"), b"armed").unwrap();
    // Fail the actual checkpoint after persisted vectors and reader reload,
    // before cache publication. A directory refuses the write even as root.
    std::fs::create_dir(gate.with_extension("after_reader_before_vectors.seen")).unwrap();
    let gate_env = QueueEnvironment::set("FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE", &gate);
    let phase_env = QueueEnvironment::set("FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE", "never-wait");
    let committed = manager
        .admit_ha_metadata_action_wait(
            "docs",
            &index,
            metadata::MetadataAction {
                operation: "replace_commit".into(),
                payload: serde_json::json!({"id":"cache-publication","parts":1}),
                replay: None,
                client: None,
            },
            None,
        )
        .await
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(2), async {
        while context.pipeline_check().is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let watermark = oplog.committed_seq().unwrap();
    let status = manager.get_task(&committed.id).unwrap();
    let disk = crate::vector::index::VectorIndex::load(
        &root.path().join("docs/vectors"),
        usearch::ffi::MetricKind::Cos,
    )
    .unwrap();
    let replacement = disk.get("replacement").unwrap();
    let persisted = persisted_vector_files(&root.path().join("docs/vectors"));
    manager.graceful_shutdown().await;
    let retained_cache = manager.get_vector_index("docs").is_some();

    let files_unchanged = persisted_vector_files(&root.path().join("docs/vectors")) == persisted;
    drop(gate_env);
    drop(phase_env);
    let config = log.config.clone();
    drop(disk);
    drop(context);
    drop(oplog);
    drop(index);
    drop(log);
    drop(manager);
    assert!(
        held,
        "replacement publication refusal did not hold its captured generation"
    );
    assert_eq!(watermark, baseline);
    assert_eq!(replacement, Some(vec![0., 1., 0.]));
    assert!(!matches!(status.status, TaskStatus::Failed(_)));
    assert!(status.committed_oplog_seqs.is_none());
    assert!(
        files_unchanged,
        "cache eviction changed replacement vector files"
    );
    let reopened = IndexManager::new(root.path());
    reopened.enable_ha_log(config).await.unwrap();
    assert_eq!(
        reopened
            .get_document("docs", "replacement")
            .unwrap()
            .unwrap()
            .to_json()["marker"],
        "complete"
    );
    assert!(reopened
        .get_document("docs", "vector-baseline")
        .unwrap()
        .is_none());
    let vectors = reopened.get_vector_index("docs").unwrap();
    assert_eq!(
        vectors.read().unwrap().get("replacement").unwrap(),
        Some(vec![0., 1., 0.])
    );
    assert_eq!(vectors.read().unwrap().len(), 1);
    reopened.graceful_shutdown().await;
    assert!(
        !retained_cache,
        "replacement worker retained its pre-publication vector cache"
    );
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_one_stage_generic_failure_certifies_close_and_removes() {
    one_stage_generic_failure_closes_owned_writer(false).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline4_one_stage_final_flush_generic_failure_certifies_close_and_removes() {
    one_stage_generic_failure_closes_owned_writer(true).await;
}

#[cfg(feature = "vector-search")]
async fn one_stage_generic_failure_closes_owned_writer(final_flush: bool) {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    std::env::set_var("FLAPJACK_HA_PIPELINE", "0");
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log, _index) = capture_vector_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let context = log.index_context("docs").unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.committed_seq().unwrap();
    let gate = root.path().join("received-generic");
    let _gate = final_flush.then(|| QueueEnvironment::set("FLAPJACK_HA_TEST_DOCUMENT_GATE", &gate));
    let _batch = QueueEnvironment::set(
        "FLAPJACK_WRITE_QUEUE_BATCH_SIZE",
        if final_flush { "1000000" } else { "1" },
    );
    let fault = fail_next_finalization_for_test(
        "docs",
        FinalizationFaultPoint::BeforeCommittedSeqPublication,
    );
    let _task = manager
        .add_documents(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"generic-tail", "_vectors":{"default":[0.,1.,0.]}
            }))
            .unwrap()],
        )
        .unwrap();
    let owner = manager
        .write_task_handles
        .get("docs")
        .unwrap()
        .value()
        .clone();
    let drained = if final_flush {
        drain_at_received_boundary(&manager, &gate).await
    } else {
        tokio::time::timeout(Duration::from_secs(2), async {
            while context.pipeline_check().is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("generic post-save failure did not hold its captured generation");
        manager.drain_all_write_queues().await
    };
    let fired = fault.was_triggered();
    drop(fault);
    let held = context.pipeline_check().is_err();
    let certified = owner.closed_ha_pipeline_generation();
    let committed = oplog.committed_seq().unwrap();
    let disk = crate::vector::index::VectorIndex::load(
        &root.path().join("docs/vectors"),
        usearch::ffi::MetricKind::Cos,
    )
    .unwrap();
    assert_eq!(disk.get("vector-baseline").unwrap(), Some(vec![1., 0., 0.]));
    assert_eq!(disk.get("generic-tail").unwrap(), Some(vec![0., 1., 0.]));
    let removed = matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            log.perform_remove(&manager, &context)
        )
        .await,
        Ok(Ok(RemovalOutcome::Removed))
    );
    manager.graceful_shutdown().await;
    assert!(
        fired && held,
        "fixture must reach a generic failure after vector persistence"
    );
    assert!(
        drained.is_err(),
        "drain must retain the publication failure"
    );
    assert_eq!(committed, before);
    assert_eq!(
        certified,
        Some(context.generation()),
        "real native close must certify its captured generation"
    );
    assert!(
        removed,
        "completed generic-failure owner blocked local removal"
    );
}

#[cfg(feature = "vector-search")]
async fn drain_at_received_boundary(
    manager: &Arc<IndexManager>,
    gate: &std::path::Path,
) -> crate::error::Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !gate.with_extension("reached").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("worker missed the received-operation boundary");
    let draining_manager = Arc::clone(manager);
    let draining = tokio::spawn(async move { draining_manager.drain_all_write_queues().await });
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        while manager.write_queues.contains_key("docs") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    std::fs::write(gate.with_extension("release"), b"continue").unwrap();
    let drained = tokio::time::timeout(Duration::from_secs(3), draining).await;
    assert!(
        closed.is_ok(),
        "sender did not close at the paused operation"
    );
    drained.expect("final flush did not complete").unwrap()
}

#[path = "pipeline_fairness_tests.rs"]
mod fairness_tests;

#[path = "pipeline_idle_hold_tests.rs"]
mod idle_hold_tests;

#[path = "pipeline_concurrent_wake_tests.rs"]
mod concurrent_wake_tests;

#[cfg(feature = "vector-search")]
#[path = "pipeline_idle_review_tests.rs"]
mod idle_review_tests;

/// An HA settings row rewrites by the one record-rewrite rule: a tokenizer
/// setting (here `separatorsToIndex`) restamps the records written before it,
/// so they answer like a record written after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn ha_tokenizer_setting_rewrites_records_written_before_it() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, _log) = super::tests::capture_writer_fixture(root.path()).await;
    let doc = |id: &str| {
        Document::from_json(&serde_json::json!({"objectID": id, "title": "c# guide"})).unwrap()
    };
    manager
        .add_documents_durable("docs", vec![doc("before")])
        .await
        .unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let payload = serde_json::json!({"searchableAttributes": ["title"], "separatorsToIndex": "#"});
    let task = manager
        .admit_ha_metadata_action_wait(
            "docs",
            &index,
            metadata::MetadataAction {
                operation: "settings".into(),
                payload,
                replay: None,
                client: None,
            },
            None,
        )
        .await
        .unwrap();
    let applied = tokio::time::timeout(Duration::from_secs(10), async {
        while !manager
            .get_task(&task.id)
            .is_ok_and(|t| t.status == TaskStatus::Succeeded)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    manager
        .add_documents_durable("docs", vec![doc("after")])
        .await
        .unwrap();
    assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
    let found = manager.search("docs", "#", None, None, 10).unwrap();
    let mut ids: Vec<_> = found
        .documents
        .iter()
        .map(|hit| hit.document.id.clone())
        .collect();
    ids.sort();
    manager.graceful_shutdown().await;
    assert!(applied, "the settings row was not applied");
    assert_eq!(ids, ["after", "before"]);
}

#[path = "reservation_tests.rs"]
mod reservation_tests;

#[path = "pipeline_no_effect_follower_tests.rs"]
mod no_effect_follower_tests;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn no_effect_writer_tasks_never_commit_or_reload_in_either_pipeline_mode() {
    use std::sync::atomic::AtomicUsize;
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        let root = tempfile::tempdir().unwrap();
        let tenant = "no_effect_writer_counts";
        let (_server, manager, log) =
            super::tests::capture_named_writer_fixture(root.path(), tenant).await;
        assert_eq!(
            log.index_context(tenant)
                .unwrap()
                .config()
                .pipeline_enabled(),
            pipeline
        );
        let index = manager.get_or_load(tenant).unwrap();
        let commits = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&commits);
        let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
            tenant,
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let reloads = index.reload_count_for_test.load(Ordering::Relaxed);
        let before = manager
            .get_existing_oplog(tenant)
            .unwrap()
            .unwrap()
            .current_seq();
        for _ in 0..4 {
            manager.make_noop_task_durable(tenant).await.unwrap();
        }
        let no_effect_commits = commits.load(Ordering::Relaxed);
        let no_effect_reloads = index.reload_count_for_test.load(Ordering::Relaxed) - reloads;
        let rows = manager
            .get_existing_oplog(tenant)
            .unwrap()
            .unwrap()
            .read_since(before)
            .unwrap();
        manager
            .add_documents_durable(
                tenant,
                vec![
                    Document::from_json(&serde_json::json!({"objectID":"after-markers"})).unwrap(),
                ],
            )
            .await
            .unwrap();
        manager.graceful_shutdown().await;
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|row| row.op_type == "task_complete"));
        assert_eq!(no_effect_commits, 0, "pipeline={pipeline}");
        assert_eq!(no_effect_reloads, 0, "pipeline={pipeline}");
        assert_eq!(
            commits.load(Ordering::Relaxed),
            1,
            "only the following record needs a commit"
        );
        assert_eq!(
            index.reload_count_for_test.load(Ordering::Relaxed) - reloads,
            1
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline8_durable_ack_waits_for_exact_rows_not_apply() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::tests::capture_writer_fixture(root.path()).await;
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let permit = oplog.acquire_snapshot().await.unwrap();
    let task = manager
        .add_documents(
            "docs",
            vec![
                Document::from_json(&serde_json::json!({"objectID":"early", "marker":"durable"}))
                    .unwrap(),
            ],
        )
        .unwrap();
    let acknowledged = tokio::time::timeout(
        Duration::from_secs(2),
        manager.wait_for_write_durable(&task.id),
    )
    .await;
    let pending = manager.get_task(&task.id).unwrap();
    let published_before_apply = log.task_published(&pending).unwrap();
    drop(permit);
    let published = tokio::time::timeout(Duration::from_secs(5), async {
        while !log
            .task_published(&manager.get_task(&task.id).unwrap())
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    manager.graceful_shutdown().await;
    assert!(
        acknowledged.is_ok_and(|result| result.is_ok()),
        "S3-confirmed row waited for APPLY"
    );
    assert_ne!(pending.status, TaskStatus::Succeeded);
    assert!(
        !published_before_apply,
        "confirmation must not publish an unapplied task"
    );
    assert!(published.is_ok());
}
