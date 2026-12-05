//! The deleted-index hold: after an HTTP DELETE removed an index, creating
//! that name as a write's side effect is refused for the hold.
use super::*;
use crate::types::Document;
use std::time::Duration;
use tempfile::TempDir;

const HOLD: Duration = Duration::from_secs(300);

fn record(object_id: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": object_id})).unwrap()
}

fn assert_missing_index(result: Result<()>, tenant: &str) {
    match result {
        Err(FlapjackError::TenantNotFound(name)) if name == tenant => {}
        other => panic!("expected the missing-index error for {tenant}, got {other:?}"),
    }
}

async fn deleted_by_request(manager: &IndexManager, tenant: &str) {
    manager.create_tenant(tenant).unwrap();
    manager
        .delete_tenant_for_request(&tenant.to_string())
        .await
        .unwrap();
}

#[tokio::test]
async fn write_target_create_is_refused_until_the_hold_ends() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.set_deleted_index_hold(HOLD);
    let tenant = "held";
    deleted_by_request(&manager, tenant).await;

    assert_missing_index(
        manager.create_tenant_with_cause(tenant, CreateCause::WriteTarget),
        tenant,
    );
    assert!(!tmp.path().join(tenant).exists());
    assert_missing_index(manager.refuse_write_to_deleted_index(tenant), tenant);

    manager.age_deleted_index_for_test(tenant, Duration::from_secs(299));
    assert_missing_index(
        manager.create_tenant_with_cause(tenant, CreateCause::WriteTarget),
        tenant,
    );
    assert!(!tmp.path().join(tenant).exists());

    manager.age_deleted_index_for_test(tenant, Duration::from_secs(2));
    manager.refuse_write_to_deleted_index(tenant).unwrap();
    manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap();
    assert!(tmp.path().join(tenant).join("meta.json").is_file());
}

#[tokio::test]
async fn the_hold_at_zero_records_nothing() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    let tenant = "not-held";
    deleted_by_request(&manager, tenant).await;

    manager.refuse_write_to_deleted_index(tenant).unwrap();
    manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap();
    assert!(tmp.path().join(tenant).join("meta.json").is_file());
}

#[tokio::test]
async fn only_a_request_delete_of_an_existing_index_is_recorded() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.set_deleted_index_hold(HOLD);

    manager.create_tenant("internal-delete").unwrap();
    manager
        .delete_tenant(&"internal-delete".to_string())
        .await
        .unwrap();
    manager
        .create_tenant_with_cause("internal-delete", CreateCause::WriteTarget)
        .unwrap();

    let _ = manager
        .delete_tenant_for_request(&"never-existed".to_string())
        .await;
    manager
        .create_tenant_with_cause("never-existed", CreateCause::WriteTarget)
        .unwrap();
}

#[tokio::test]
async fn explicit_creation_brings_the_name_back_and_writes_proceed() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.set_deleted_index_hold(HOLD);
    let tenant = "recreated";
    deleted_by_request(&manager, tenant).await;

    manager.create_tenant(tenant).unwrap();
    manager.refuse_write_to_deleted_index(tenant).unwrap();
    manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap();
    manager
        .add_documents_sync(tenant, vec![record("after")])
        .await
        .unwrap();
    assert_eq!(manager.tenant_doc_count(tenant), Some(1));
}

#[tokio::test]
async fn records_clear_creates_the_write_target_only() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.set_deleted_index_hold(HOLD);
    deleted_by_request(&manager, "cleared-target").await;
    deleted_by_request(&manager, "cleared-replica").await;

    assert_missing_index(
        manager
            .clear_index_documents_with_cause("cleared-target", CreateCause::WriteTarget)
            .await,
        "cleared-target",
    );
    assert!(!tmp.path().join("cleared-target").exists());
    // A standard replica cleared alongside its primary is not the target.
    manager
        .clear_index_documents("cleared-replica")
        .await
        .unwrap();
    assert!(tmp.path().join("cleared-replica/meta.json").is_file());
}

/// A write that races a DELETE ends in one of the two orders: it lands before
/// and is deleted with the index, or it is refused. Nothing survives the
/// DELETE's answer.
#[tokio::test]
async fn a_write_racing_the_delete_never_leaves_an_index_behind() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.set_deleted_index_hold(HOLD);
    let tenant = "raced";
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![record("before")])
        .await
        .unwrap();

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let manager = Arc::clone(&manager);
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            let mut attempts = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                attempts += 1;
                if manager
                    .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
                    .is_ok()
                {
                    let _ = manager.add_documents(tenant, vec![record("racing")]);
                }
                tokio::task::yield_now().await;
            }
            attempts
        })
    };
    tokio::task::yield_now().await;
    manager
        .delete_tenant_for_request(&tenant.to_string())
        .await
        .unwrap();
    // Keep writing for a while after the DELETE answered.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    assert!(writer.await.unwrap() > 0);

    assert!(
        !tmp.path().join(tenant).exists(),
        "no write may bring the index back after the DELETE answered"
    );
}
