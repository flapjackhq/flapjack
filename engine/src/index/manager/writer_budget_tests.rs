//! Writer-budget scope: one cap per manager, so unrelated managers in the same
//! test process cannot take each other's writer slots.
use super::*;

/// The core test binary runs thousands of managers in one process. With a
/// process-wide budget, writers held by unrelated tests refused a manager's
/// maintenance writer (`TooManyConcurrentWrites { current: 41, max: 40 }` in
/// `clear_invalidates_preclear_write_admission`). Hold every slot of another
/// manager's budget: this manager's clear must still get its writer, while its
/// own indexes still share one cap.
#[tokio::test]
async fn another_managers_full_writer_budget_does_not_refuse_this_managers_clear() {
    let other_root = TempDir::new().unwrap();
    let other = IndexManager::new(other_root.path());
    other.create_tenant("held").unwrap();
    let other_budget = Arc::clone(other.get_or_load("held").unwrap().memory_budget());
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let tenant = "cleared";
    manager.create_tenant(tenant).unwrap();

    let mut held = Vec::new();
    while let Ok(writer) = other_budget.acquire_writer() {
        held.push(writer);
    }
    assert_eq!(held.len(), other_budget.max_concurrent_writers());

    manager.clear_index_documents(tenant).await.unwrap();

    // The cap itself is unchanged: this manager's own full budget refuses.
    let own_budget = Arc::clone(manager.get_or_load(tenant).unwrap().memory_budget());
    let mut own = Vec::new();
    while let Ok(writer) = own_budget.acquire_writer() {
        own.push(writer);
    }
    assert_eq!(own.len(), own_budget.max_concurrent_writers());
    let refused = manager.clear_index_documents(tenant).await;
    assert!(
        matches!(refused, Err(FlapjackError::TooManyConcurrentWrites { .. })),
        "a manager's own writers must still count against its cap; got {refused:?}"
    );
}
