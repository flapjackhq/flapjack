//! Actual on-disk HA recovery, with no remote namespace activated or S3 I/O.
use super::*;
use crate::index::ha_log::{
    task_numbers::TaskFrame,
    tests::{config, Credentials},
    Cursor,
};
use serde_json::{json, Value};

async fn crash_image(tail: Vec<Value>) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let path = root.path().join("docs");
    let settings = IndexSettings {
        embedders: Some(HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    };
    settings.save(path.join("settings.json")).unwrap();
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&json!({
                "objectID":"stored-x","title":"stored baseline","_vectors":{"default":[1.,0.,0.]}
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    assert_eq!(
        manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("stored-x")
            .unwrap(),
        Some(vec![1., 0., 0.])
    );
    let oplog = manager.get_oplog("docs").unwrap();
    assert_eq!(oplog.committed_seq().unwrap(), Some(1));
    manager.graceful_shutdown().await;
    let total = tail.len();
    let operations = tail
        .into_iter()
        .enumerate()
        .map(|(ordinal, body)| {
            let mut payload = json!({"objectID":body["objectID"],"body":body});
            TaskFrame {
                number: 7_000_000_000_000,
                ordinal,
                total,
                eligible: true,
            }
            .insert(&mut payload)
            .unwrap();
            ("upsert".to_string(), payload)
        })
        .collect::<Vec<_>>();
    oplog
        .append_batch_for_task("crash-tail", &operations)
        .unwrap();
    assert_eq!(oplog.committed_seq().unwrap(), Some(1));
    crate::index::ha_log::save_recovered_cursor(
        &path,
        "recovery-test",
        "",
        Cursor {
            slot: 1,
            source_seq: 1,
            hash: crate::index::ha_log::sha256(b"baseline checkpoint"),
        },
    )
    .unwrap();
    drop(oplog);
    drop(manager);
    root
}

async fn recovery_manager(root: &Path) -> Arc<IndexManager> {
    let manager = IndexManager::new(root);
    let mut cfg = config("http://127.0.0.1:9");
    // Attach the real bounded HA recovery mode without activating any remote
    // namespace. The local crash image is the subject, not S3 transport.
    cfg.identities.clear();
    manager.enable_ha_log(cfg).await.unwrap();
    manager
}

#[tokio::test]
#[serial_test::serial]
async fn ha_rows_recovery_strips_vectors_before_native_document_conversion() {
    let _env = Credentials::local();
    let root = crash_image(vec![
        json!({"objectID":"tail","title":"new","_vectors":{"default":[0.,1.,0.]}}),
    ])
    .await;
    let manager = recovery_manager(root.path()).await;
    manager.get_or_load("docs").unwrap();
    let document = manager.get_document("docs", "tail").unwrap().unwrap();
    assert!(
        !document.fields.contains_key("_vectors"),
        "recovery indexed the stripped vector payload"
    );
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_rows_recovery_keeps_only_configured_embedder_vectors() {
    let _env = Credentials::local();
    let root = crash_image(vec![json!({"objectID":"tail","_vectors":{
        "default":[0.,1.,0.],"unconfigured":[0.,0.,1.]
    }})])
    .await;
    let manager = recovery_manager(root.path()).await;
    manager.get_or_load("docs").unwrap();
    let vectors = manager.get_vector_index("docs").unwrap();
    assert_eq!(
        vectors.read().unwrap().get("tail").unwrap(),
        Some(vec![0., 1., 0.])
    );
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_rows_recovery_preserves_stored_and_earlier_window_vectors() {
    let _env = Credentials::local();
    let tail = (0..110).map(|i| json!({"objectID":format!("tail-{i}"),"padding":"x".repeat(90_000),"_vectors":{"default":[1.,0.1+i as f64*0.01,0.]}})).collect::<Vec<_>>();
    assert!(serde_json::to_vec(&tail).unwrap().len() > 8 * 1024 * 1024);
    let root = crash_image(tail).await;
    let manager = recovery_manager(root.path()).await;
    manager.get_or_load("docs").unwrap();
    let vectors = manager.get_vector_index("docs").unwrap();
    {
        let vectors = vectors.read().unwrap();
        assert_eq!(vectors.len(), 111);
        assert_eq!(vectors.get("stored-x").unwrap(), Some(vec![1., 0., 0.]));
        assert_eq!(vectors.get("tail-0").unwrap(), Some(vec![1., 0.1, 0.]));
        assert_eq!(vectors.get("tail-109").unwrap(), Some(vec![1., 1.19, 0.]));
        assert_eq!(
            vectors.search(&[1., 0., 0.], 1).unwrap()[0].doc_id,
            "stored-x"
        );
    }
    for id in ["stored-x", "tail-0", "tail-109"] {
        assert!(manager.get_document("docs", id).unwrap().is_some());
    }
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_rows_recovery_vector_save_failure_cannot_advance_committed() {
    let _env = Credentials::local();
    let root = crash_image(vec![
        json!({"objectID":"tail","_vectors":{"default":[0.,1.,0.]}}),
    ])
    .await;
    let path = root.path().join("docs");
    let manager = recovery_manager(root.path()).await;
    let fault = crate::index::fail_next_directory_sync_for_test(&path.join("vectors"));
    assert!(
        manager.get_or_load("docs").is_err(),
        "failed vector persistence certified a recovered tail"
    );
    assert!(fault.was_triggered());
    assert_eq!(read_checked_committed_seq(&path).unwrap(), Some(1));
    drop(fault);
    manager.get_or_load("docs").unwrap();
    let vectors = manager.get_vector_index("docs").unwrap();
    assert_eq!(vectors.read().unwrap().len(), 2);
    manager.graceful_shutdown().await;
}

/// Test 7: the HA rows writer stamps each record it recovers.
#[tokio::test]
#[serial_test::serial]
async fn ha_rows_recovery_stamps_every_recovered_record() {
    let _env = Credentials::local();
    let root = crash_image(vec![
        json!({"objectID":"tail-a","title":"lamp"}),
        json!({"objectID":"tail-b","title":"red lamp"}),
    ])
    .await;
    let manager = recovery_manager(root.path()).await;
    super::tag_writer_tests::assert_fully_stamped(&manager, "docs", "HA rows recovery");
    assert!(manager.get_document("docs", "tail-b").unwrap().is_some());
    manager.graceful_shutdown().await;
}
