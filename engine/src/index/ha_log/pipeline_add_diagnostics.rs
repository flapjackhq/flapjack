//! Failure-only, memory-only observations; the successful path adds no setup.
use super::*;
use crate::types::TaskInfo;
use serde_json::json;

pub(super) async fn add_durable(
    manager: &IndexManager,
    tenant: &str,
    documents: Vec<Document>,
) -> TaskInfo {
    // The same admission and immediate single wait as add_documents_durable.
    let task = manager
        .admit_documents_durable_wait(tenant, documents)
        .await
        .unwrap_or_else(|error| fail_add(manager, tenant, None, error));
    manager
        .wait_for_write_durable(&task.id)
        .await
        .unwrap_or_else(|error| fail_add(manager, tenant, Some(&task), error));
    task
}

fn fail_add(
    manager: &IndexManager,
    tenant: &str,
    task: Option<&TaskInfo>,
    error: FlapjackError,
) -> ! {
    // Preserve the original error first, before attempting any observation.
    // One panic carries the whole message; no second output or confirmation.
    let original = format!("{error:?}: {error}; HA durable add failed");
    // No blocking task lookup, oplog opening, or committed-watermark disk read.
    let rows = match manager.oplogs.try_get(tenant) {
        dashmap::try_result::TryResult::Present(oplog) => json!({
            "rows": oplog.current_seq(), "upload_ceiling": oplog.ha_upload_ceiling(),
        }),
        dashmap::try_result::TryResult::Absent => json!("absent"),
        dashmap::try_result::TryResult::Locked => json!("busy"),
    };
    let log = manager.ha_log();
    let ha = log.map(|log| {
        match log.indexes.try_read() {
            Ok(indexes) => indexes.get(tenant).map(|upload| json!({
                "confirmed": upload.confirmed.load(Ordering::Acquire),
                "applied": upload.applied.load(Ordering::Acquire),
                "hold_reason": upload.held.try_lock().map(|held| json!(*held)).unwrap_or_else(|_| json!("busy or poisoned")),
                "uploaded": upload.journal.try_lock().map(|journal| json!({"source_seq": journal.cursor.source_seq, "slot": journal.cursor.slot})).unwrap_or_else(|_| json!("busy")),
            })).unwrap_or_else(|| json!("absent")),
            Err(_) => json!("busy or poisoned"),
        }
    });
    panic!("{original}; tenant={tenant}; pipeline={:?}; task at admission={:?}; rows={rows}; HA={ha:?}",
        log.map(|log| log.config.pipeline_enabled()),
        task.map(|task| (task.numeric_id, task.id.as_str(), &task.status)));
}
