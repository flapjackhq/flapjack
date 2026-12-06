//! Restart with a record whose conversion panics already admitted.
//!
//! An admitted write is replayed when the index loads. Before, a record whose
//! conversion panicked ended the replay thread, so every load failed: every
//! search and write on the index answered 500 until it was deleted. Now the
//! record is rejected at replay like any invalid record: the index loads, its
//! earlier version stays, the write is not replayed again, and the index
//! takes writes. The panic is injected, so this does not depend on any one
//! conversion bug still existing.
use super::*;
use crate::index::document::panic_on_conversion_for_test;
use crate::index::write_queue::admission::{
    WriteAdmissionRecord, WriteAdmissionStore, WriteAdmissionTicket,
};
use tempfile::TempDir;

fn titled(object_id: &str, title: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": object_id, "title": title})).unwrap()
}

fn title_of(document: Option<Document>) -> Option<FieldValue> {
    document.and_then(|document| document.fields.get("title").cloned())
}

fn hit_ids(manager: &IndexManager, tenant: &str, query: &str) -> Vec<String> {
    let mut ids: Vec<_> = manager
        .search(tenant, query, None, None, 10)
        .expect("search answers")
        .documents
        .iter()
        .map(|hit| hit.document.id.clone())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn admitted_poison_upsert_replays_without_deleting_the_old_version() {
    let tmp = TempDir::new().unwrap();
    let tenant = "poison_replay";
    let task_id = format!("task_{tenant}_poisoned");

    // A stored earlier version, then an upsert of the same record that was
    // admitted (its admission record is durable) and never committed: the
    // folder a crash, or the old panic, leaves behind.
    {
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(tenant).unwrap();
        manager
            .add_documents_durable(tenant, vec![titled("poison-replay", "oldversion")])
            .await
            .unwrap();
        manager.graceful_shutdown().await;
    }
    WriteAdmissionStore::open(tmp.path(), tenant)
        .unwrap()
        .append_record(WriteAdmissionRecord::new(
            WriteAdmissionTicket::new(tenant.to_string(), publication::PublicationEpoch(0)),
            task_id.clone(),
            10_001,
            1,
            vec![WriteAction::Upsert(titled("poison-replay", "newversion"))],
        ))
        .unwrap();

    let _poison = panic_on_conversion_for_test("poison-replay");
    let manager = IndexManager::new(tmp.path());
    let stored = manager
        .get_document(tenant, "poison-replay")
        .expect("the index loads and replays the admitted write");
    assert_eq!(
        title_of(stored),
        Some(FieldValue::Text("oldversion".to_string())),
        "the rejected upsert must not delete the earlier version"
    );
    assert_eq!(hit_ids(&manager, tenant, "oldversion"), ["poison-replay"]);
    assert!(hit_ids(&manager, tenant, "newversion").is_empty());
    assert!(
        WriteAdmissionStore::open(tmp.path(), tenant)
            .unwrap()
            .load_records()
            .unwrap()
            .is_empty(),
        "the rejected write is not replayed again"
    );
    let task = manager
        .get_task(&task_id)
        .expect("the replayed task is known");
    assert_eq!(task.status, TaskStatus::Succeeded);
    assert_eq!(task.indexed_documents, 0);
    assert_eq!(task.rejected_count, 1);
    assert_eq!(task.rejected_documents[0].doc_id, "poison-replay");

    manager
        .add_documents_durable(tenant, vec![titled("after-replay", "afterwards")])
        .await
        .expect("the next ordinary write publishes");
    assert_eq!(hit_ids(&manager, tenant, "afterwards"), ["after-replay"]);
    manager.graceful_shutdown().await;
}
