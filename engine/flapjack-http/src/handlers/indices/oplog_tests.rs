use super::*;
use crate::test_helpers::TestStateBuilder;
use flapjack::index::manager::publication::{publication_admission_is_fenced, PublicationTarget};
use tempfile::TempDir;
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn clear_before_first_read_after_restart_removes_unreplayed_records() {
    use flapjack::index::oplog::{OpLog, OpLogOperation};
    let tmp = TempDir::new().unwrap();
    let tenant = "clear-unreplayed-tail".to_string();
    {
        let manager = flapjack::IndexManager::new(tmp.path());
        manager.create_tenant(&tenant).unwrap();
        let log = OpLog::open(&tmp.path().join(&tenant).join("oplog"), &tenant, "source").unwrap();
        log.append_operations_for_task("pending-write", vec![OpLogOperation::local(
            "upsert", serde_json::json!({"objectID":"pending", "body":{"objectID":"pending","name":"older write"}}),
        )]).unwrap();
        assert_eq!(log.read_since(0).unwrap().len(), 1);
    }
    let state = TestStateBuilder::new(&tmp).build_shared();
    clear_index_impl(&state, &tenant).await.unwrap();
    assert_eq!(state.manager.tenant_doc_count(&tenant), Some(0));
    assert!(state
        .manager
        .get_document(&tenant, "pending")
        .unwrap()
        .is_none());
    state.manager.graceful_shutdown().await;
    drop(state);
    let manager = flapjack::IndexManager::new(tmp.path());
    assert!(manager.get_document(&tenant, "pending").unwrap().is_none());
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn clear_preserves_every_index_resource_and_survives_restart() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant = "clear-all-resources".to_string();
    state.manager.create_tenant(&tenant).unwrap();
    state
        .manager
        .add_documents_sync(
            &tenant,
            vec![flapjack::types::Document::from_json(
                &serde_json::json!({"objectID":"old","name":"cobalt"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    let replica = "clear-all-resources-replica";
    state.manager.create_tenant(replica).unwrap();
    state
        .manager
        .add_documents_sync(
            replica,
            vec![flapjack::Document::from_json(
                &serde_json::json!({"objectID":"old","name":"replica"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    let primary_settings = flapjack::index::settings::IndexSettings {
        replicas: Some(vec![replica.into()]),
        ..Default::default()
    };
    primary_settings
        .save(tmp.path().join(&tenant).join("settings.json"))
        .unwrap();
    let replica_resource = tmp.path().join(replica).join("future-resource.json");
    std::fs::write(&replica_resource, b"replica configuration").unwrap();
    #[cfg(feature = "vector-search")]
    {
        let mut vectors =
            flapjack::vector::index::VectorIndex::new(3, flapjack::vector::MetricKind::Cos)
                .unwrap();
        vectors.add("old", &[1.0, 0.0, 0.0]).unwrap();
        vectors
            .save(&tmp.path().join(&tenant).join("vectors"))
            .unwrap();
        state.manager.set_vector_index(&tenant, vectors);
    }
    let root = tmp.path().join(&tenant);
    let resources = [
        "settings.json",
        "rules.json",
        "synonyms.json",
        "relevance.json",
        "future-resource.json",
        "recommend_rules/model.json",
    ];
    let mut saved = Vec::new();
    for (n, name) in resources.into_iter().enumerate() {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        if name != "settings.json" {
            std::fs::write(&path, format!("{{\"resource\":{n}}}")).unwrap();
        }
        saved.push((name, std::fs::read(path).unwrap()));
    }
    clear_index_impl(&state, &tenant).await.unwrap();
    assert_eq!(state.manager.tenant_doc_count(&tenant), Some(0));
    assert_eq!(state.manager.tenant_doc_count(replica), Some(0));
    assert_eq!(
        std::fs::read(&replica_resource).unwrap(),
        b"replica configuration"
    );
    assert!(
        !root.join("vectors").exists(),
        "cleared record vectors must not survive on disk"
    );
    #[cfg(feature = "vector-search")]
    assert!(state.manager.get_vector_index(&tenant).is_none());
    for (name, bytes) in &saved {
        assert_eq!(std::fs::read(root.join(name)).unwrap(), *bytes, "{name}");
    }
    state.manager.graceful_shutdown().await;
    drop(state);
    let manager = flapjack::IndexManager::new(tmp.path());
    assert!(manager.get_document(&tenant, "old").unwrap().is_none());
    for (name, bytes) in &saved {
        assert_eq!(
            std::fs::read(root.join(name)).unwrap(),
            *bytes,
            "{name} after restart"
        );
    }
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn metadata_oplog_lifecycle_replacement_waits_for_append_readback() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant_id = "metadata_lifecycle_receipt";
    state.manager.create_tenant(tenant_id).unwrap();
    assert!(state.replication_manager.is_none());
    let mut appended = state
        .manager
        .append_oplog(tenant_id, "clear_index", serde_json::json!({}))
        .await
        .unwrap();
    let manager = Arc::clone(&state.manager);
    let runtime = tokio::runtime::Handle::current();
    let mut replacement = tokio::task::spawn_blocking(move || {
        runtime.block_on(async move {
            manager.delete_tenant(&tenant_id.to_string()).await.unwrap();
            manager.create_tenant(tenant_id).unwrap();
        });
    });
    let target = PublicationTarget::new(tenant_id).unwrap();
    timeout(Duration::from_secs(5), async {
        while !publication_admission_is_fenced(tmp.path(), &target) && !replacement.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(publication_admission_is_fenced(tmp.path(), &target));
    assert!(
        timeout(Duration::from_millis(50), &mut replacement)
            .await
            .is_err(),
        "replacement must not remove the appended row before readback"
    );
    let row = appended.read_entry().unwrap();
    assert_eq!(row.seq, 1);
    assert_eq!(row.op_type, "clear_index");
    assert_eq!(row.payload, serde_json::json!({}));
    drop(appended);
    timeout(Duration::from_secs(5), replacement)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        state
            .manager
            .get_or_create_oplog(tenant_id)
            .unwrap()
            .current_seq(),
        0
    );
}

#[tokio::test]
async fn metadata_oplog_receipt_authenticates_the_appended_operation() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant_id = "metadata_lifecycle_readback_corrupt";
    state.manager.create_tenant(tenant_id).unwrap();
    let mut appended = state
        .manager
        .append_oplog(
            tenant_id,
            "copy_index",
            serde_json::json!({"destination": "copy"}),
        )
        .await
        .unwrap();
    let row = appended.read_entry().unwrap();
    let segment = std::fs::read_dir(tmp.path().join(tenant_id).join("oplog"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let mut wrong_sequence = row.clone();
    wrong_sequence.seq += 1;
    let mut wrong_tenant = row.clone();
    wrong_tenant.tenant_id = "replacement_tenant".to_string();
    let mut wrong_operation = row.clone();
    wrong_operation.op_type = "move_index".to_string();
    let mut wrong_payload = row;
    wrong_payload.payload = serde_json::json!({"destination": "replacement"});
    for (case, bytes) in [
        ("missing row", Vec::new()),
        ("corrupt row", b"not json\n".to_vec()),
        (
            "wrong sequence",
            serde_json::to_vec(&wrong_sequence).unwrap(),
        ),
        ("wrong tenant", serde_json::to_vec(&wrong_tenant).unwrap()),
        (
            "wrong operation",
            serde_json::to_vec(&wrong_operation).unwrap(),
        ),
        ("wrong payload", serde_json::to_vec(&wrong_payload).unwrap()),
    ] {
        std::fs::write(&segment, bytes).unwrap();
        assert!(
            appended.read_entry().is_err(),
            "readback must reject {case} even without peer replication"
        );
    }
}

#[tokio::test]
async fn metadata_oplog_lifecycle_receipt_rejects_same_sequence_replacement() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant_id = "metadata_lifecycle_same_sequence_replacement";
    state.manager.create_tenant(tenant_id).unwrap();
    let mut appended = state
        .manager
        .append_oplog(
            tenant_id,
            "copy_index",
            serde_json::json!({"destination": "original"}),
        )
        .await
        .unwrap();
    let mut replacement = appended.read_entry().unwrap();
    replacement.tenant_id = "replacement_tenant".to_string();
    replacement.op_type = "move_index".to_string();
    replacement.payload = serde_json::json!({"destination": "replacement"});
    let segment = std::fs::read_dir(tmp.path().join(tenant_id).join("oplog"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let mut bytes = serde_json::to_vec(&replacement).unwrap();
    bytes.push(b'\n');
    std::fs::write(segment, bytes).unwrap();

    assert!(
        appended.read_entry().is_err(),
        "a lifecycle replacement cannot substitute a different row at the receipt sequence"
    );
}

#[tokio::test]
async fn metadata_oplog_lifecycle_helper_publishes_without_peer_replication() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant_id = "metadata_lifecycle_no_peers";
    state.manager.create_tenant(tenant_id).unwrap();
    for op_type in ["clear_index", "move_index", "copy_index"] {
        let payload = serde_json::json!({"index_name": tenant_id});
        replicate_oplog_entry(&state, tenant_id, op_type, payload.clone())
            .await
            .unwrap();
        let oplog = state.manager.get_oplog(tenant_id).unwrap();
        assert_eq!(oplog.committed_seq().unwrap(), Some(oplog.current_seq()));
        let row = oplog
            .read_since(oplog.current_seq() - 1)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(row.op_type, op_type);
        assert_eq!(row.payload, payload);
    }
}

/// Followers replay the primary's oplog. A clear whose standard replica fails
/// after the primary was cleared must still have recorded the primary's clear,
/// or followers keep records the primary no longer has.
#[tokio::test]
async fn a_failed_replica_clear_still_records_the_primary_clear() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant = "clear-replica-fails".to_string();
    let replica = "clear-replica-fails-replica";
    state.manager.create_tenant(&tenant).unwrap();
    let doc = serde_json::json!({"objectID":"old","name":"cobalt"});
    let docs = vec![flapjack::types::Document::from_json(&doc).unwrap()];
    state
        .manager
        .add_documents_sync(&tenant, docs)
        .await
        .unwrap();
    state.manager.create_tenant(replica).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        replicas: Some(vec![replica.into()]),
        ..Default::default()
    };
    settings
        .save(tmp.path().join(&tenant).join("settings.json"))
        .unwrap();
    // The replica's index can no longer be opened, so its clear fails.
    state.manager.unload(&replica.to_string()).unwrap();
    std::fs::remove_file(tmp.path().join(replica).join("meta.json")).unwrap();

    let result = clear_index_impl(&state, &tenant).await;

    assert!(result.is_err(), "the replica's clear must fail: {result:?}");
    assert_eq!(state.manager.tenant_doc_count(&tenant), Some(0));
    let oplog = state.manager.get_existing_oplog(&tenant).unwrap().unwrap();
    let rows = oplog.read_since(0).unwrap();
    assert!(
        rows.iter().any(|row| row.op_type == "clear_index"),
        "the primary was cleared but its oplog has no clear: {:?}",
        rows.iter().map(|row| &row.op_type).collect::<Vec<_>>()
    );
}

/// A client that disconnects drops the request future. The primary's clear,
/// its oplog row and its standard replicas' clears run as one spawned unit, so
/// a request dropped while the clear waits still ends with the primary and its
/// replicas cleared and the row followers replay.
#[tokio::test]
async fn a_dropped_clear_request_still_clears_and_records_the_primary() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let tenant = "clear-dropped-request".to_string();
    let replica = "clear-dropped-request-replica";
    for name in [tenant.as_str(), replica] {
        state.manager.create_tenant(name).unwrap();
        let doc = serde_json::json!({"objectID":"old","name":"cobalt"});
        let docs = vec![flapjack::types::Document::from_json(&doc).unwrap()];
        state.manager.add_documents_sync(name, docs).await.unwrap();
    }
    let settings = flapjack::index::settings::IndexSettings {
        replicas: Some(vec![replica.into()]),
        ..Default::default()
    };
    settings
        .save(tmp.path().join(&tenant).join("settings.json"))
        .unwrap();
    // Hold a write at its commit so the clear waits in its drain.
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let _hold = state.manager.set_before_tantivy_commit_hook_for_test(
        &tenant,
        Arc::new(move |_| {
            let _ = entered_tx.try_send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
        }),
    );
    let write = {
        let (manager, tenant) = (Arc::clone(&state.manager), tenant.clone());
        let held = serde_json::json!({"objectID":"held"});
        let docs = vec![flapjack::types::Document::from_json(&held).unwrap()];
        tokio::spawn(async move { manager.add_documents_sync(&tenant, docs).await })
    };
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("the write must reach its commit");

    let dropped = timeout(
        Duration::from_millis(300),
        clear_index_impl(&state, &tenant),
    )
    .await;
    assert!(
        dropped.is_err(),
        "the clear must still be waiting: {dropped:?}"
    );
    release_tx.send(()).unwrap();
    write.await.unwrap().unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let recorded = state
            .manager
            .get_existing_oplog(&tenant)
            .unwrap()
            .unwrap()
            .read_since(0)
            .unwrap()
            .iter()
            .any(|row| row.op_type == "clear_index");
        // The replica is cleared last, after the row.
        if recorded && state.manager.tenant_doc_count(replica) == Some(0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the dropped request's clear never finished; row recorded: {recorded}, replica {:?}",
            state.manager.tenant_doc_count(replica)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(state.manager.tenant_doc_count(&tenant), Some(0));
}
