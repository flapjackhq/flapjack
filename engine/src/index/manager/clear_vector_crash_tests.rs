//! A clear that crashes part way must never leave vectors for records it has
//! already deleted. Persisted vectors go before the Tantivy commit: a crash
//! between the two leaves records without vectors for a clear the client saw
//! fail and retries, never stale vectors after a clear that committed.
use super::*;

const TENANT: &str = "clear_vector_crash";

fn vector_doc(object_id: &str, vector: [f32; 3]) -> Document {
    Document::from_json(&serde_json::json!({
        "objectID": object_id,
        "title": object_id,
        "_vectors": {"default": vector},
    }))
    .unwrap()
}

/// A manager whose index holds two committed records with saved vectors.
async fn seeded_manager(root: &TempDir) -> Arc<IndexManager> {
    let manager = IndexManager::new(root.path());
    manager.create_tenant(TENANT).unwrap();
    IndexSettings {
        embedders: Some(HashMap::from([(
            "default".to_string(),
            serde_json::json!({"source": "userProvided", "dimensions": 3}),
        )])),
        ..Default::default()
    }
    .save(root.path().join(TENANT).join("settings.json"))
    .unwrap();
    manager
        .add_documents_sync(
            TENANT,
            vec![
                vector_doc("one", [1.0, 0.0, 0.0]),
                vector_doc("two", [0.0, 1.0, 0.0]),
            ],
        )
        .await
        .unwrap();
    assert!(root.path().join(TENANT).join("vectors").exists());
    manager
}

/// Commit two records with vectors, then run a clear that panics (the crash)
/// at the named clear checkpoint, and drop the manager.
async fn clear_crashing_at(root: &TempDir, checkpoint: &'static str) {
    let manager = seeded_manager(root).await;
    let _hook = manager.set_configuration_load_hook_for_test(Arc::new(move |tenant, kind| {
        if tenant == TENANT && kind == checkpoint {
            panic!("crash at {checkpoint}");
        }
    }));
    let clearing = Arc::clone(&manager);
    let crashed = tokio::spawn(async move { clearing.clear_index_documents(TENANT).await }).await;
    assert!(
        crashed.is_err_and(|error| error.is_panic()),
        "the clear must crash at {checkpoint}"
    );
}

fn vector_hits(manager: &IndexManager) -> usize {
    manager.get_vector_index(TENANT).map_or(0, |index| {
        index
            .read()
            .unwrap()
            .search(&[1.0, 1.0, 0.0], 10)
            .unwrap()
            .len()
    })
}

#[tokio::test]
async fn crash_after_the_clear_commit_leaves_no_vectors() {
    let root = TempDir::new().unwrap();
    clear_crashing_at(&root, "clear-committed").await;

    let restarted = IndexManager::new(root.path());
    restarted.get_or_load(TENANT).unwrap();
    assert_eq!(restarted.tenant_doc_count(TENANT), Some(0));
    assert!(
        restarted.get_vector_index(TENANT).is_none(),
        "no vector may be published for a cleared index"
    );
    assert_eq!(
        vector_hits(&restarted),
        0,
        "a vector search must return nothing"
    );
}

#[tokio::test]
async fn crash_after_the_vector_removal_keeps_records_and_a_retried_clear_succeeds() {
    let root = TempDir::new().unwrap();
    clear_crashing_at(&root, "clear-vectors-removed").await;

    let restarted = IndexManager::new(root.path());
    restarted.get_or_load(TENANT).unwrap();
    assert_eq!(restarted.tenant_doc_count(TENANT), Some(2));
    assert!(restarted.get_document(TENANT, "one").unwrap().is_some());
    assert_eq!(
        restarted
            .search(TENANT, "two", None, None, 10)
            .unwrap()
            .total,
        1
    );
    assert_eq!(vector_hits(&restarted), 0);

    restarted.clear_index_documents(TENANT).await.unwrap();
    assert_eq!(restarted.tenant_doc_count(TENANT), Some(0));
}

/// The clear settles a cold tail before it deletes anything, and that replay
/// saves the tail's vectors. The removal must come after it, or a committed
/// clear leaves the tail's vectors on disk.
#[tokio::test]
async fn clear_of_an_unsaved_vector_tail_leaves_no_vectors() {
    let root = TempDir::new().unwrap();
    {
        let manager = seeded_manager(&root).await;
        // Dies after its Tantivy commit, before its vectors are saved or
        // committed_seq advances: its rows stay in the tail.
        let _fault = crate::index::write_queue::fail_next_finalization_for_test(
            TENANT,
            FinalizationFaultPoint::AfterTantivyCommitBeforeVersionReceipts,
        );
        let task = manager
            .add_documents(TENANT, vec![vector_doc("tail", [0.0, 0.0, 1.0])])
            .unwrap();
        assert!(manager.wait_for_write_durable(&task.id).await.is_err());
        let committed_seq = crate::index::oplog::read_committed_seq(&root.path().join(TENANT));
        assert!(manager.get_oplog(TENANT).unwrap().current_seq() > committed_seq);
    }

    let restarted = IndexManager::new(root.path());
    restarted.clear_index_documents(TENANT).await.unwrap();
    assert_eq!(restarted.tenant_doc_count(TENANT), Some(0));
    assert_eq!(
        vector_hits(&restarted),
        0,
        "no vectors served after the clear"
    );
    assert!(
        !root.path().join(TENANT).join("vectors").exists(),
        "no vectors on disk after the clear"
    );
    drop(restarted);

    let again = IndexManager::new(root.path());
    again.get_or_load(TENANT).unwrap();
    assert_eq!(again.tenant_doc_count(TENANT), Some(0));
    assert!(
        again.get_vector_index(TENANT).is_none(),
        "no vectors after a restart"
    );
}
