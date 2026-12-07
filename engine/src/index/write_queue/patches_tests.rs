//! Partial updates merged on the index's write thread.
use crate::error::FlapjackError;
use crate::index::manager::IndexManager;
use crate::index::partial_update::{PartialPatch, RecordPatches};
use crate::index::write_queue::{
    fail_compensation_attempts_for_test, fail_next_finalization_for_test, FinalizationFaultPoint,
};
use crate::types::Document;
use serde_json::json;
use std::time::Duration;

fn doc(value: serde_json::Value) -> Document {
    Document::from_json(&value).unwrap()
}

/// A durable wait that times out after its task's cleanup failed may answer
/// success "for replay" only when an admission record exists to replay. A
/// task admitted with no record (every partial update, and the single-record
/// save) must answer the retryable timeout instead.
#[tokio::test(flavor = "current_thread")]
async fn timeout_after_failed_cleanup_is_retryable_for_a_task_without_admission_record() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tenant = "timeout_without_record";
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![doc(json!({"objectID": "seed"}))])
        .await
        .unwrap();
    let _commit_fault =
        fail_next_finalization_for_test(tenant, FinalizationFaultPoint::BeforeTantivyCommit);
    let _cleanup_fault = fail_compensation_attempts_for_test(tenant, 2);
    let task = manager
        .add_documents(tenant, vec![doc(json!({"objectID": "live", "v": 1}))])
        .unwrap();
    let handle = manager
        .write_task_handles
        .get(tenant)
        .map(|entry| entry.clone())
        .unwrap();
    assert!(
        handle.drain(tenant.to_string()).await.is_err(),
        "precondition: the failed cleanup stops the worker"
    );
    let result = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, Duration::from_millis(25))
        .await;
    assert!(
        matches!(result, Err(FlapjackError::WriteAckTimeout)),
        "a task with no admission record has nothing to replay, got {result:?}"
    );
}

fn increment_patch() -> RecordPatches {
    RecordPatches::new(
        "counter",
        vec![PartialPatch {
            body: json!({"count": {"_operation": "Increment", "value": 1}})
                .as_object()
                .unwrap()
                .clone(),
            create_if_not_exists: true,
            position: None,
        }],
    )
}

/// The same rule for a partial update: it is admitted with no record.
#[tokio::test(flavor = "current_thread")]
async fn timeout_after_failed_cleanup_is_retryable_for_a_partial_update() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tenant = "timeout_partial_update";
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(
            tenant,
            vec![doc(json!({"objectID": "counter", "count": 0}))],
        )
        .await
        .unwrap();
    let _commit_fault =
        fail_next_finalization_for_test(tenant, FinalizationFaultPoint::BeforeTantivyCommit);
    let _cleanup_fault = fail_compensation_attempts_for_test(tenant, 2);
    let task = manager
        .apply_document_changes(tenant, vec![], vec![], vec![increment_patch()])
        .unwrap();
    let handle = manager
        .write_task_handles
        .get(tenant)
        .map(|entry| entry.clone())
        .unwrap();
    assert!(handle.drain(tenant.to_string()).await.is_err());
    let result = manager
        .wait_for_write_durable_with_timeout_for_test(&task.id, Duration::from_millis(25))
        .await;
    assert!(
        matches!(result, Err(FlapjackError::WriteAckTimeout)),
        "got {result:?}"
    );
}

fn count(manager: &IndexManager, tenant: &str) -> i64 {
    match manager
        .get_document(tenant, "counter")
        .unwrap()
        .unwrap()
        .fields["count"]
    {
        crate::types::FieldValue::Integer(count) => count,
        ref other => panic!("count is {other:?}"),
    }
}

/// A crash between the log append and the Tantivy commit, or after the
/// commit before version receipts, with the fourth of four increments. The
/// first withdraws the row (exactly 3 after restart); when that withdrawal
/// also fails, the synced row replays at restart (4); the second has the
/// record in Tantivy (4). The client was told the fourth failed in every
/// case, and no admission file ever holds a patch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_mid_commit_counts_each_increment_as_its_row_survives() {
    for (point, cleanup_fails, expected) in [
        (
            FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit,
            false,
            3,
        ),
        (
            FinalizationFaultPoint::AfterOplogAppendBeforeTantivyCommit,
            true,
            4,
        ),
        (
            FinalizationFaultPoint::AfterTantivyCommitBeforeVersionReceipts,
            false,
            4,
        ),
    ] {
        let case = format!("{point:?} cleanup_fails={cleanup_fails}");
        let tmp = tempfile::TempDir::new().unwrap();
        let tenant = "crash_increments";
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(tenant).unwrap();
        manager
            .add_documents_sync(
                tenant,
                vec![doc(json!({"objectID": "counter", "count": 0}))],
            )
            .await
            .unwrap();
        for _ in 0..3 {
            let task = manager
                .apply_document_changes(tenant, vec![], vec![], vec![increment_patch()])
                .unwrap();
            manager.wait_for_write_durable(&task.id).await.unwrap();
        }
        let _fault = fail_next_finalization_for_test(tenant, point);
        let _cleanup = cleanup_fails.then(|| fail_compensation_attempts_for_test(tenant, 2));
        let task = manager
            .apply_document_changes(tenant, vec![], vec![], vec![increment_patch()])
            .unwrap();
        let crashed = manager.wait_for_write_durable(&task.id).await;
        assert!(crashed.is_err(), "{case}: {crashed:?}");
        let admission_dir = tmp
            .path()
            .join(tenant)
            .join(crate::index::write_queue::admission::WRITE_ADMISSION_DIR);
        let holds_patch = std::fs::read_dir(&admission_dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path())
                    .is_ok_and(|text| text.contains("PartialUpdate"))
            });
        assert!(!holds_patch, "{case}: an admission file holds a patch");
        let _ = manager.unload(&tenant.to_string());
        drop(manager);

        let restarted = IndexManager::new(tmp.path());
        restarted.get_or_load(tenant).unwrap();
        assert_eq!(count(&restarted, tenant), expected, "{case}");
        // The next increment lands on the recovered count.
        let task = restarted
            .apply_document_changes(tenant, vec![], vec![], vec![increment_patch()])
            .unwrap();
        restarted.wait_for_write_durable(&task.id).await.unwrap();
        assert_eq!(count(&restarted, tenant), expected + 1, "{case}");
    }
}

fn patch(object_id: &str, body: serde_json::Value, create_if_not_exists: bool) -> RecordPatches {
    RecordPatches::new(
        object_id,
        vec![PartialPatch {
            body: body.as_object().unwrap().clone(),
            create_if_not_exists,
            position: None,
        }],
    )
}

fn stored(manager: &IndexManager, tenant: &str, object_id: &str) -> Option<serde_json::Value> {
    manager
        .get_document(tenant, object_id)
        .unwrap()
        .map(|document| {
            let mut json = document.to_json();
            let fields = json.as_object_mut().unwrap();
            fields.remove("_id");
            fields.remove("objectID");
            json
        })
}

fn live_records(manager: &IndexManager, tenant: &str) -> u64 {
    manager
        .get_or_load(tenant)
        .unwrap()
        .reader()
        .searcher()
        .num_docs()
}

/// One operation that deletes or saves a record and then patches it applies
/// in order: the patch merges onto the delete or the save, and the record is
/// written once (`apply_document_changes` queues deletes, saves, patches).
pub(crate) async fn operation_applies_delete_or_save_then_patch_in_order(
    manager: &IndexManager,
    tenant: &str,
) {
    let seed = |id: &str| doc(json!({"objectID": id, "old": true}));
    let send = |deletes: Vec<String>, docs: Vec<Document>, patches: Vec<RecordPatches>| async move {
        let task = manager
            .apply_document_changes(tenant, deletes, docs, patches)
            .unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
    };
    send(
        vec![],
        vec![seed("deleted"), seed("gone"), seed("saved")],
        vec![],
    )
    .await;
    let before = live_records(manager, tenant);
    send(
        vec!["deleted".into(), "gone".into()],
        vec![doc(json!({"objectID": "saved", "s": 1}))],
        vec![
            patch("deleted", json!({"p": 1}), true),
            patch("gone", json!({"p": 1}), false),
            patch("saved", json!({"p": 1}), true),
        ],
    )
    .await;
    assert_eq!(stored(manager, tenant, "deleted"), Some(json!({"p": 1})));
    assert_eq!(stored(manager, tenant, "gone"), None);
    assert_eq!(
        stored(manager, tenant, "saved"),
        Some(json!({"s": 1, "p": 1}))
    );
    assert_eq!(
        live_records(manager, tenant),
        before - 1,
        "each record once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operation_applies_delete_or_save_then_patch_in_order_on_an_ordinary_index() {
    let tmp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("in_order").unwrap();
    operation_applies_delete_or_save_then_patch_in_order(&manager, "in_order").await;
}

/// Bases read ahead under a cap far smaller than the batch's records: each
/// patch gets the record a plain single-record read gives, each base is
/// decoded once, and the decoded records held between patches (counted
/// here) stay within the cap plus one record.
#[tokio::test(flavor = "current_thread")]
async fn capped_read_ahead_gives_the_uncapped_bases_and_holds_at_most_the_cap() {
    use super::{held_bytes, read_record, PatchBases};
    use crate::index::write_queue::{WriteAction, WriteOp};
    let tmp = tempfile::TempDir::new().unwrap();
    let tenant = "read_ahead_cap";
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant(tenant).unwrap();
    let records = (0..200)
        .map(|n| doc(json!({"objectID": format!("r{n}"), "n": n, "pad": format!("{n:0>1000}")})))
        .collect();
    manager.add_documents_sync(tenant, records).await.unwrap();
    let index = manager.get_or_load(tenant).unwrap();
    // Batch order unlike index order, one absent id, and one id patched twice.
    let ids: Vec<String> = (0..200)
        .map(|n| format!("r{}", n * 7 % 200))
        .chain(["absent".to_string(), "r0".to_string()])
        .collect();
    let ops = [WriteOp {
        task_id: "read_ahead".into(),
        actions: (ids.iter())
            .map(|id| WriteAction::PartialUpdate(patch(id, json!({"x": 1}), true)))
            .collect(),
    }];
    // About five records; one record counts under 1,500 bytes.
    let cap = 6_000;
    let mut capped = PatchBases::for_ops(&index, &ops).unwrap();
    capped.cap = cap;
    let mut most_held = 0;
    for id in &ids {
        let base = capped.base(&index, id).unwrap();
        let held: usize = (capped.published.iter())
            .filter_map(|(_, (record, _))| Some(held_bytes(&record.as_ref()?.fields)))
            .sum();
        assert!(held <= cap + 1_500, "{held} bytes held after {id}");
        most_held = most_held.max(held);
        let expected = read_record(&index, id).unwrap();
        assert_eq!(
            base.map(|d| d.to_json()),
            expected.map(|d| d.to_json()),
            "{id}"
        );
        capped.resolved_one(id);
    }
    assert!(most_held > cap / 2, "records were read ahead: {most_held}");
    assert_eq!(capped.decoded.0, 200, "each base is decoded once");
    assert_eq!(capped.held, 0, "every base read ahead was taken");
}

/// A save staged in the batch after its record was read ahead is the base of
/// that record's later patch, not the read-ahead copy.
#[test]
fn patch_after_a_save_of_a_record_read_ahead_merges_onto_the_save() {
    use super::PatchBases;
    use crate::index::write_queue::{
        prepare_write_actions, PreparedWriteOperation, WriteAction, WriteOp,
        WritePreparationContext,
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let schema = crate::index::schema::Schema::builder().build();
    let index = std::sync::Arc::new(crate::index::Index::create(tmp.path(), schema).unwrap());
    let mut seed = index
        .inner()
        .writer_with_num_threads(1, 50_000_000)
        .unwrap();
    for id in ["a", "x"] {
        let record = doc(json!({"objectID": id, "old": true}));
        seed.add_document(index.converter().to_tantivy(&record, None).unwrap())
            .unwrap();
    }
    seed.commit().unwrap();
    drop(seed);
    index.reload().unwrap().build();

    let op = |actions| WriteOp {
        task_id: "t".into(),
        actions,
    };
    let ops = vec![
        op(vec![WriteAction::PartialUpdate(patch(
            "a",
            json!({"p": 1}),
            true,
        ))]),
        op(vec![WriteAction::Upsert(doc(
            json!({"objectID": "x", "saved": true}),
        ))]),
        op(vec![WriteAction::PartialUpdate(patch(
            "x",
            json!({"p": 2}),
            true,
        ))]),
    ];
    let mut bases = PatchBases::for_ops(&index, &ops).unwrap();
    let mut writer = index.writer().unwrap();
    let mut context = WritePreparationContext {
        index: &index,
        settings: None,
        writer: &mut writer,
        id_field: index.inner().schema().get_field("_id").unwrap(),
        #[cfg(feature = "vector-search")]
        embedder_configs: &[],
    };
    let mut last = None;
    for (at, op) in ops.into_iter().enumerate() {
        let mut prepared = PreparedWriteOperation::new(op.task_id, "1".into());
        prepare_write_actions(&mut context, &mut prepared, op.actions, &mut bases).unwrap();
        if at == 0 {
            assert!(bases.published.contains_key("x"), "x is read ahead with a");
        }
        last = Some(prepared);
    }
    let (_, _, staged) = last
        .unwrap()
        .valid_docs
        .pop()
        .expect("the patch of x is staged");
    let merged = (index.converter())
        .from_tantivy(staged, &index.inner().schema(), "x".into())
        .unwrap()
        .to_json();
    assert_eq!(
        (merged.get("old"), &merged["saved"], &merged["p"]),
        (None, &json!(true), &json!(2))
    );
}

/// A record's own `_id` attribute is content, not its name, so it counts
/// toward the merged record's size like any other attribute.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merged_record_counts_an_id_attribute_toward_its_size() {
    let tmp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("id_attribute").unwrap();
    let seed = doc(json!({"objectID": "r", "_id": "x".repeat(99_990)}));
    let task = manager.add_documents("id_attribute", vec![seed]).unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    let task = manager
        .apply_document_changes(
            "id_attribute",
            vec![],
            vec![],
            vec![patch("r", json!({"more": "y".repeat(100)}), true)],
        )
        .unwrap();
    match manager.wait_for_write_durable(&task.id).await {
        Err(FlapjackError::InvalidDocument(message)) => {
            assert!(message.contains("is too big size="), "{message}")
        }
        other => panic!("an oversize record with an _id attribute was applied: {other:?}"),
    }
    assert_eq!(
        stored(&manager, "id_attribute", "r").unwrap().get("more"),
        None
    );
}

fn increment(object_id: &str) -> RecordPatches {
    patch(
        object_id,
        json!({"count": {"_operation": "Increment", "value": 1}}),
        true,
    )
}

fn looked_up(prefix: &str) -> Vec<String> {
    let lookups = super::BASE_LOOKUPS.lock().unwrap();
    let mut ids: Vec<String> = lookups
        .iter()
        .filter(|id| id.starts_with(prefix))
        .cloned()
        .collect();
    ids.sort();
    ids
}

/// A partial-update request reads its bases before admission, so the write
/// thread, which every later write waits behind, reads none that is unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_thread_reads_no_base_read_before_admission_and_unchanged() {
    let tmp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("read_before").unwrap();
    let ids: Vec<String> = (0..50).map(|n| format!("unchanged-{n}")).collect();
    let records = ids
        .iter()
        .map(|id| doc(json!({"objectID": id, "count": 1})));
    (manager.add_documents_sync("read_before", records.collect()))
        .await
        .unwrap();
    let mut patches: Vec<_> = ids.iter().map(|id| increment(id)).collect();
    patches.push(increment("unchanged-absent"));
    let task = manager
        .apply_document_changes_wait("read_before", vec![], vec![], patches)
        .await
        .unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    assert_eq!(looked_up("unchanged-"), Vec::<String>::new());
    for id in &ids {
        assert_eq!(
            stored(&manager, "read_before", id).unwrap()["count"],
            json!(2)
        );
    }
    assert_eq!(
        stored(&manager, "read_before", "unchanged-absent").unwrap()["count"],
        json!(1)
    );
}

/// Records that keep every segment under the merge policy's deleted-docs
/// ratio (0.3), so a delete leaves its segment in place and only its delete
/// bitset tells the record is gone.
fn fillers(prefix: &str) -> Vec<Document> {
    (0..20)
        .map(|n| doc(json!({"objectID": format!("{prefix}-filler-{n}"), "count": 0})))
        .collect()
}

/// A record written after its base was read ahead (saved over, deleted,
/// deleted and saved again, or created while absent at the read) is read
/// again on the write thread, and the patch applies onto the newer state.
/// (Whether the unchanged record is read again depends on segment merges;
/// the test above holds the write thread to no reads for unchanged records.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_written_after_its_read_ahead_is_read_again_and_keeps_the_write() {
    let tmp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "read_again";
    manager.create_tenant(tenant).unwrap();
    let mut seed = fillers("again");
    seed.extend(
        [
            "again-saved",
            "again-deleted",
            "again-readded",
            "again-kept",
        ]
        .map(|id| doc(json!({"objectID": id, "count": 1}))),
    );
    manager.add_documents_sync(tenant, seed).await.unwrap();
    let ids = [
        "again-saved",
        "again-deleted",
        "again-readded",
        "again-created",
        "again-kept",
    ];
    let patches = ids.map(increment).to_vec();
    let index = manager.get_or_load(tenant).unwrap();
    super::read_patch_bases(&index, &patches).unwrap();
    let deleted = vec!["again-deleted".to_string(), "again-readded".to_string()];
    manager
        .delete_documents_durable(tenant, deleted)
        .await
        .unwrap();
    let later = [
        ("again-saved", 10),
        ("again-readded", 30),
        ("again-created", 20),
    ]
    .map(|(id, count)| doc(json!({"objectID": id, "count": count})));
    manager
        .add_documents_sync(tenant, later.to_vec())
        .await
        .unwrap();
    let task = manager
        .apply_document_changes(tenant, vec![], vec![], patches)
        .unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    let expected = [
        ("again-saved", 11),
        ("again-deleted", 1),
        ("again-readded", 31),
        ("again-created", 21),
        ("again-kept", 2),
    ];
    for (id, count) in expected {
        assert_eq!(
            stored(&manager, tenant, id).unwrap()["count"],
            json!(count),
            "{id}"
        );
    }
}

/// A read made before admission is used only on the `Index` it was read
/// from. A move onto the tenant brings back segment ids the read saw, with
/// the moved index's own deletions: here the record the read found deleted
/// is live again, so it is read again and the patch lands on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_from_a_replaced_index_is_read_again_on_the_replacement() {
    let tmp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("replaced").unwrap();
    let mut seed = fillers("replaced");
    seed.push(doc(
        json!({"objectID": "moved-back", "count": 1, "kept": true}),
    ));
    manager.add_documents_sync("replaced", seed).await.unwrap();
    manager
        .copy_index("replaced", "replacement", None)
        .await
        .unwrap();
    let gone = vec!["moved-back".to_string()];
    manager
        .delete_documents_durable("replaced", gone)
        .await
        .unwrap();
    let patches = vec![increment("moved-back")];
    let index = manager.get_or_load("replaced").unwrap();
    super::read_patch_bases(&index, &patches).unwrap();
    manager.move_index("replacement", "replaced").await.unwrap();
    let task = manager
        .apply_document_changes("replaced", vec![], vec![], patches)
        .unwrap();
    manager.wait_for_write_durable(&task.id).await.unwrap();
    let record = stored(&manager, "replaced", "moved-back").unwrap();
    assert_eq!(record, json!({"count": 2, "kept": true}));
    assert_eq!(looked_up("moved-back"), ["moved-back"]);
}
