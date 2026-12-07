//! Restart recovery of an ordinary (non-HA) index whose oplog holds vector
//! writes above `committed_seq` must keep every vector persisted before that
//! tail, not rebuild the vector index from the tail alone.
use super::*;

fn vector_doc(object_id: &str, vector: [f32; 3]) -> Document {
    Document::from_json(&serde_json::json!({
        "objectID": object_id,
        "title": object_id,
        "_vectors": {"default": vector},
    }))
    .unwrap()
}

// Fires after the Tantivy commit and before the vectors are saved.
const BEFORE_VECTOR_SAVE: FinalizationFaultPoint =
    FinalizationFaultPoint::AfterTantivyCommitBeforeVersionReceipts;
// Fires after the vectors are saved and before committed_seq advances.
const AFTER_VECTOR_SAVE: FinalizationFaultPoint =
    FinalizationFaultPoint::AfterVersionTransactionBeforeCommittedSeq;

fn plain_doc(object_id: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": object_id, "title": object_id})).unwrap()
}

fn save_user_provided_settings(tenant_path: &Path) {
    IndexSettings {
        embedders: Some(HashMap::from([(
            "default".to_string(),
            serde_json::json!({"source": "userProvided", "dimensions": 3}),
        )])),
        ..Default::default()
    }
    .save(tenant_path.join("settings.json"))
    .unwrap();
}

/// Commit and persist `baseline` (Tantivy, vectors/ and committed_seq), then
/// run one batch. With a fault it dies after its Tantivy commit and before
/// committed_seq advances, so its rows stay in the oplog tail; without one it
/// commits normally (the clean run the crash runs are compared with).
async fn index_with_uncommitted_vector_tail(
    temp_dir: &TempDir,
    tenant_id: &str,
    fault: Option<FinalizationFaultPoint>,
    baseline: Vec<Document>,
    tail_deletes: Vec<String>,
    tail_upserts: Vec<Document>,
) {
    let manager = IndexManager::new(temp_dir.path());
    manager.create_tenant(tenant_id).unwrap();
    save_user_provided_settings(&temp_dir.path().join(tenant_id));
    let baseline_len = baseline.iter().filter(|doc| doc.id != "plain").count();
    manager
        .add_documents_sync(tenant_id, baseline)
        .await
        .unwrap();
    let tenant_path = temp_dir.path().join(tenant_id);
    let persisted = crate::vector::index::VectorIndex::load(
        &tenant_path.join("vectors"),
        usearch::ffi::MetricKind::Cos,
    )
    .unwrap();
    assert_eq!(
        persisted.len(),
        baseline_len,
        "baseline vectors must be on disk"
    );

    let _fault = fault.map(|fault_point| {
        crate::index::write_queue::fail_next_finalization_for_test(tenant_id, fault_point)
    });
    let task = manager
        .apply_document_changes(tenant_id, tail_deletes, tail_upserts, Vec::new())
        .unwrap();
    let outcome = manager.wait_for_write_durable(&task.id).await;
    if fault.is_none() {
        outcome.unwrap();
        return;
    }
    assert!(outcome.is_err());
    let committed_seq = crate::index::oplog::read_committed_seq(&tenant_path);
    assert!(
        manager.get_oplog(tenant_id).unwrap().current_seq() > committed_seq,
        "the failed batch must leave its rows above committed_seq"
    );
}

/// Restart from the same folder and return the published vector index and the
/// one recovery persisted.
fn restart_vectors(
    temp_dir: &TempDir,
    tenant_id: &str,
) -> (
    Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>,
    crate::vector::index::VectorIndex,
) {
    let restarted = IndexManager::new(temp_dir.path());
    restarted.get_or_load(tenant_id).unwrap();
    let published = restarted
        .get_vector_index(tenant_id)
        .expect("restart must publish a vector index");
    let persisted = crate::vector::index::VectorIndex::load(
        &temp_dir.path().join(tenant_id).join("vectors"),
        usearch::ffi::MetricKind::Cos,
    )
    .unwrap();
    (published, persisted)
}

fn vector_ids(index: &crate::vector::index::VectorIndex) -> BTreeSet<String> {
    index
        .search(&[1.0, 1.0, 1.0], 100)
        .unwrap()
        .into_iter()
        .map(|result| result.doc_id)
        .collect()
}

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[tokio::test]
async fn restart_with_vector_tail_keeps_vectors_committed_before_it() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "vector_tail_restart";
    index_with_uncommitted_vector_tail(
        &temp_dir,
        tenant_id,
        Some(BEFORE_VECTOR_SAVE),
        vec![
            vector_doc("old-1", [1.0, 0.0, 0.0]),
            vector_doc("old-2", [0.0, 1.0, 0.0]),
            vector_doc("old-3", [0.0, 0.0, 1.0]),
        ],
        Vec::new(),
        vec![
            vector_doc("new-1", [1.0, 1.0, 0.0]),
            vector_doc("new-2", [0.0, 1.0, 1.0]),
        ],
    )
    .await;

    let (published, persisted) = restart_vectors(&temp_dir, tenant_id);
    let expected = ids(&["old-1", "old-2", "old-3", "new-1", "new-2"]);
    let published = published.read().unwrap();
    assert_eq!(
        vector_ids(&published),
        expected,
        "vector search after restart"
    );
    assert_eq!(published.len(), expected.len());
    assert_eq!(
        vector_ids(&persisted),
        expected,
        "vectors persisted by recovery"
    );
    assert_eq!(persisted.len(), expected.len());
}

/// Ranked (id, distance) answer of one vector search; ties sort by id.
fn ranked(index: &crate::vector::index::VectorIndex, query: &[f32]) -> Vec<(String, i64)> {
    let mut results: Vec<_> = index
        .search(query, 100)
        .unwrap()
        .into_iter()
        .map(|result| (result.doc_id, (result.distance * 10_000.0).round() as i64))
        .collect();
    results.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    results
}

/// The tail updates one older vector, deletes another and adds one. A crash
/// before the vector save and a crash after it (the tail is replayed over a
/// vectors/ folder that already holds it) both match a clean run.
#[tokio::test]
async fn restart_with_vector_tail_applies_its_update_and_delete_over_older_vectors() {
    let mut clean_answer = None;
    for fault in [None, Some(BEFORE_VECTOR_SAVE), Some(AFTER_VECTOR_SAVE)] {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "vector_tail_mixed_restart";
        index_with_uncommitted_vector_tail(
            &temp_dir,
            tenant_id,
            fault,
            vec![
                vector_doc("updated", [1.0, 0.0, 0.0]),
                vector_doc("deleted", [0.0, 1.0, 0.0]),
                vector_doc("untouched-1", [0.0, 0.0, 1.0]),
                vector_doc("untouched-2", [1.0, 1.0, 0.0]),
            ],
            vec!["deleted".to_string()],
            vec![
                vector_doc("updated", [0.0, 1.0, 1.0]),
                vector_doc("new", [1.0, 0.0, 1.0]),
            ],
        )
        .await;

        let (published, persisted) = restart_vectors(&temp_dir, tenant_id);
        let expected = ids(&["updated", "untouched-1", "untouched-2", "new"]);
        let published = published.read().unwrap();
        for (label, index) in [("published", &*published), ("persisted", &persisted)] {
            assert_eq!(vector_ids(index), expected, "{fault:?} {label} vector ids");
            assert_eq!(
                index.len(),
                expected.len(),
                "{fault:?} {label} vector count"
            );
            assert_eq!(
                index.search(&[0.0, 1.0, 1.0], 1).unwrap()[0].doc_id,
                "updated",
                "{fault:?} {label}: the tail's update must win over the older vector"
            );
            assert!(
                index.get("deleted").unwrap().is_none(),
                "{fault:?} {label}: delete holds"
            );
        }
        let answer = ranked(&published, &[0.0, 1.0, 1.0]);
        let clean = clean_answer.get_or_insert_with(|| answer.clone());
        assert_eq!(
            &answer, clean,
            "{fault:?}: search answer differs from a clean run"
        );
    }
}

/// A tail with no vector effect (an upsert without vectors, or a delete of a
/// record without one) leaves every older vector served after restart.
#[tokio::test]
async fn restart_with_vector_tail_without_vector_effect_keeps_older_vectors() {
    let tails: [(Vec<String>, Vec<Document>); 2] = [
        (Vec::new(), vec![plain_doc("plain-new")]),
        (vec!["plain".to_string()], Vec::new()),
    ];
    for (tail_deletes, tail_upserts) in tails {
        let temp_dir = TempDir::new().unwrap();
        let tenant_id = "vector_tail_no_vector_effect";
        index_with_uncommitted_vector_tail(
            &temp_dir,
            tenant_id,
            Some(BEFORE_VECTOR_SAVE),
            vec![
                vector_doc("old-1", [1.0, 0.0, 0.0]),
                vector_doc("old-2", [0.0, 1.0, 0.0]),
                plain_doc("plain"),
            ],
            tail_deletes.clone(),
            tail_upserts,
        )
        .await;

        let (published, persisted) = restart_vectors(&temp_dir, tenant_id);
        let expected = ids(&["old-1", "old-2"]);
        assert_eq!(
            vector_ids(&published.read().unwrap()),
            expected,
            "tail deletes {tail_deletes:?}: older vectors after restart"
        );
        assert_eq!(vector_ids(&persisted), expected);
    }
}

/// A tree that will not open is rebuilt from the retained log alone, which
/// may hold fewer records than the persisted vectors: the published vectors
/// must be exactly those of records the rebuilt tree holds.
#[tokio::test]
async fn rebuild_from_log_keeps_only_vectors_of_records_it_rebuilds() {
    let temp_dir = TempDir::new().unwrap();
    let tenant_id = "vector_rebuild_from_log";
    let tenant_path = temp_dir.path().join(tenant_id);
    std::fs::create_dir_all(&tenant_path).unwrap();
    save_user_provided_settings(&tenant_path);
    // Vectors of records whose log rows retention already dropped.
    let mut vectors =
        crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
    vectors.add("truncated-1", &[1.0, 0.0, 0.0]).unwrap();
    vectors.add("truncated-2", &[0.0, 1.0, 0.0]).unwrap();
    vectors.add("kept", &[0.0, 0.0, 1.0]).unwrap();
    vectors.save(&tenant_path.join("vectors")).unwrap();
    OpLog::open(&tenant_path.join("oplog"), tenant_id, "test_node")
        .unwrap()
        .append_batch(&[(
            "upsert".to_string(),
            serde_json::json!({"objectID": "kept", "body": vector_doc("kept", [0.0, 1.0, 0.0]).to_json()}),
        )])
        .unwrap();
    write_committed_seq(&tenant_path, 1).unwrap();
    // No meta.json: the tree does not open, so the load rebuilds it from the log.

    let manager = IndexManager::new(temp_dir.path());
    manager.get_or_load(tenant_id).unwrap();
    assert!(manager.get_document(tenant_id, "kept").unwrap().is_some());
    assert!(manager
        .get_document(tenant_id, "truncated-1")
        .unwrap()
        .is_none());
    let published = manager
        .get_vector_index(tenant_id)
        .expect("rebuilt vectors");
    let published = published.read().unwrap();
    assert_eq!(vector_ids(&published), ids(&["kept"]));
    assert_eq!(published.get("kept").unwrap(), Some(vec![0.0, 1.0, 0.0]));
}
