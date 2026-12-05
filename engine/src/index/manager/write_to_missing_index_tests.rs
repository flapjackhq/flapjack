//! A write that reaches an index after a DELETE removed its directory answers
//! the missing-index error and never brings the directory back.
use super::*;
use crate::types::Document;
use tempfile::TempDir;

fn record(object_id: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": object_id, "name": "late"})).unwrap()
}

fn assert_missing_index(error: &FlapjackError, tenant: &str) {
    assert!(
        matches!(error, FlapjackError::TenantNotFound(name) if name == tenant),
        "expected the missing-index error for {tenant}, got {error:?}"
    );
}

#[tokio::test]
async fn log_append_after_delete_is_missing_index_and_leaves_no_folder() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "late-log-append";
    manager.create_tenant(tenant).unwrap();
    drop(
        manager
            .append_oplog(tenant, "clear_rules", serde_json::json!({}))
            .await
            .unwrap(),
    );
    manager.delete_tenant(&tenant.to_string()).await.unwrap();
    assert!(!tmp.path().join(tenant).exists());

    let error = match manager
        .append_oplog(tenant, "clear_rules", serde_json::json!({}))
        .await
    {
        Ok(_) => panic!("a log append for a deleted index must not succeed"),
        Err(error) => error,
    };

    assert_missing_index(&error, tenant);
    assert!(
        !tmp.path().join(tenant).exists(),
        "the late append must not recreate the deleted index's folder"
    );
    manager.create_tenant(tenant).unwrap();
    assert!(tmp.path().join(tenant).join("meta.json").is_file());
}

#[tokio::test]
async fn records_write_holding_a_handle_from_before_delete_leaves_no_folder() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "late-records-write";
    manager.create_tenant(tenant).unwrap();
    let stale = manager.get_or_load(tenant).unwrap();
    manager.delete_tenant(&tenant.to_string()).await.unwrap();
    assert!(!tmp.path().join(tenant).exists());

    let error = manager
        .admit_loaded_documents_for_test(tenant, &stale, vec![record("late")])
        .expect_err("a write admitted after the DELETE must not be accepted");

    assert_missing_index(&error, tenant);
    assert!(
        !tmp.path().join(tenant).exists(),
        "a records write must not recreate the deleted index's folder"
    );
    drop(stale);
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![record("fresh")])
        .await
        .unwrap();
    assert_eq!(manager.tenant_doc_count(tenant), Some(1));
}

#[tokio::test]
async fn backpressure_resample_after_folder_removal_does_not_recreate_folder() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "late-paused-write";
    manager.create_tenant(tenant).unwrap();
    let stale = manager.get_or_load(tenant).unwrap();
    // Force a pause decision, then spend its first rejection so the next
    // admission resamples and records a new decision.
    let _pause = crate::index::write_queue::backpressure::hold_non_improving_pause_for_test(
        tmp.path(),
        tenant,
    )
    .unwrap();
    let first = manager
        .admit_loaded_documents_for_test(tenant, &stale, vec![record("first")])
        .expect_err("the held pause rejects its first admission");
    assert!(matches!(first, FlapjackError::IndexPaused(_)), "{first:?}");

    // DELETE removes the folder before it drops the write-backpressure state;
    // the resample lands in that window and records a pause decision.
    std::fs::remove_dir_all(tmp.path().join(tenant)).unwrap();
    crate::index::write_queue::backpressure::force_indeterminate_resample_for_test(
        tmp.path(),
        tenant,
    );
    let error = manager
        .admit_loaded_documents_for_test(tenant, &stale, vec![record("late")])
        .expect_err("a resample on a removed folder must not admit the write");

    // The recorded pause keeps the write from reaching its queue, so the
    // missing-index error can only come from the decision artifact's write.
    assert_missing_index(&error, tenant);
    assert!(
        !tmp.path().join(tenant).exists(),
        "the decision artifact must not recreate the deleted index's folder"
    );
    crate::index::write_queue::backpressure::remove_tenant_state(tmp.path(), tenant);
    drop(stale);
    manager.unload(&tenant.to_string()).unwrap();
    manager.create_tenant(tenant).unwrap();
    assert!(tmp.path().join(tenant).join("meta.json").is_file());
}

#[tokio::test]
async fn stopped_task_compensation_on_missing_folder_is_missing_index() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "late-compensation";

    let error = manager
        .compensate_stopped_uncommitted_task(tenant, &format!("task_{tenant}_1"))
        .expect_err("compensation has nothing to clean on a missing index");

    assert_missing_index(&error, tenant);
    assert!(!tmp.path().join(tenant).exists());
}
