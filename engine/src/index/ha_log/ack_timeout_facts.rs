// Without test cfg, the expansion is the original error expression verbatim.
#[cfg(not(test))]
macro_rules! timeout_error {
    ($($input:tt)*) => {
        FlapjackError::WriteAckTimeout
    };
}
#[cfg(test)]
macro_rules! timeout_error {
    ($log:expr,$tasks:expr,$id:expr,$tenant:expr) => {{
        $crate::index::ha_log::ack_timeout_facts::print($log, $tasks, $id, $tenant);
        FlapjackError::WriteAckTimeout
    }};
}
pub(crate) use timeout_error;

#[cfg(test)]
fn facts(
    log: &super::HaLog,
    tasks: &dashmap::DashMap<String, crate::types::TaskInfo>,
    id: &str,
    tenant: Option<&str>,
) -> serde_json::Value {
    use crate::types::TaskStatus;
    use std::sync::atomic::Ordering;
    let (task, generation) = match tasks.try_get(id) {
        dashmap::try_result::TryResult::Present(t) => {
            let status = match t.status {
                TaskStatus::Enqueued => "enqueued",
                TaskStatus::Processing => "processing",
                TaskStatus::Succeeded => "succeeded",
                TaskStatus::Failed(_) => "failed",
            };
            (
                serde_json::json!({"status":status,"certificate":t.committed_oplog_seqs.as_ref().map(|r|serde_json::json!({"count":r.len(),"first":r.first(),"last":r.last()}))}),
                t.ha_registration_generation,
            )
        }
        _ => (
            serde_json::json!({"status":"unknown","certificate":"unknown"}),
            None,
        ),
    };
    let ha = log.indexes.try_read().ok().and_then(|indexes| tenant.and_then(|t| indexes.get(t)).filter(|u| Some(u.generation) == generation).map(|u| serde_json::json!({
        "confirmed":u.confirmed.load(Ordering::Acquire),"applied":u.applied.load(Ordering::Acquire),"writable":u.writable.load(Ordering::Acquire),"stopped":u.stopped.load(Ordering::Acquire),"superseded":u.superseded.load(Ordering::Acquire)
    }))).unwrap_or(serde_json::json!("unknown"));
    #[allow(unused_mut)]
    let mut states = std::collections::BTreeMap::<char, usize>::new();
    #[allow(unused_mut)]
    let mut waits = Vec::<(u32, char, String)>::new();
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
        for entry in entries.flatten() {
            let Ok(tid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
            if let Some(state) = stat.rsplit_once(") ").and_then(|(_, s)| s.chars().next()) {
                *states.entry(state).or_default() += 1;
                if matches!(state, 'D' | 'R') {
                    waits.push((
                        tid,
                        state,
                        std::fs::read_to_string(entry.path().join("wchan"))
                            .unwrap_or_default()
                            .trim()
                            .into(),
                    ));
                }
            }
        }
    }
    serde_json::json!({"pipeline":log.config.pipeline_enabled(),"task":task,"ha":ha,"linux":cfg!(target_os="linux"),"thread_states":states,"r_d_wchan":waits})
}
#[cfg(test)]
pub(crate) fn print(
    log: &super::HaLog,
    tasks: &dashmap::DashMap<String, crate::types::TaskInfo>,
    id: &str,
    tenant: Option<&str>,
) {
    eprintln!("WRITE_ACK_TIMEOUT_FACTS {}", facts(log, tasks, id, tenant));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::ha_log::{native_phase_test_gate::NativePhaseGate, tests as fixtures};
    use crate::types::Document;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    #[serial_test::serial]
    async fn ordinary_held_commit_has_no_certificate_and_unconfirmed_row() {
        let _credentials = fixtures::Credentials::local();
        let server = wiremock::MockServer::start().await;
        fixtures::mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        manager.create_tenant("ack-facts-proof").unwrap();
        let mut config = fixtures::config(&server.uri());
        config.pipeline = false;
        config.io_timeout = Duration::from_secs(2);
        config.ack_timeout = Duration::from_secs(5);
        config.identities =
            std::collections::BTreeMap::from([("ack-facts-proof".into(), "unique-proof".into())]);
        manager.enable_ha_log(config).await.unwrap();
        let log = Arc::clone(manager.ha_log().unwrap());
        assert!(log.promote(&manager, "ack-facts-proof", 1).await.unwrap());
        let mut gate = NativePhaseGate::new("ack-facts-proof", || {});
        let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
            "ack-facts-proof",
            gate.hook(),
        );
        let task = manager
            .admit_documents_durable_wait(
                "ack-facts-proof",
                vec![Document::from_json(&serde_json::json!({"objectID":"held"})).unwrap()],
            )
            .await
            .unwrap();
        let entered = gate.reached().await;
        let row = manager
            .get_existing_oplog("ack-facts-proof")
            .unwrap()
            .unwrap()
            .current_seq();
        let result = manager.wait_for_write_durable(&task.id).await;
        let tasks = dashmap::DashMap::new();
        tasks.insert(task.id.clone(), manager.get_task(&task.id).unwrap());
        let printed_facts = facts(&log, &tasks, &task.id, Some("ack-facts-proof"));
        gate.release();
        manager.graceful_shutdown().await;
        assert!(
            entered && row > 0,
            "the event must hold the actual appended commit"
        );
        assert!(matches!(result, Err(crate::FlapjackError::WriteAckTimeout)));
        assert_eq!(printed_facts["pipeline"], false);
        assert!(
            printed_facts["task"]["certificate"].is_null(),
            "ordinary certificate is absent until commit succeeds"
        );
        assert!(
            printed_facts["ha"]["confirmed"].as_u64().unwrap() < row,
            "confirmation must precede the known appended row"
        );
    }
}
