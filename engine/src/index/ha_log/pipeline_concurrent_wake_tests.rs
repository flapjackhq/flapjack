//! More concurrent writers than the rejected shared pool must all progress.
use super::*;
use crate::index::memory::{MemoryBudget, MemoryBudgetConfig};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_more_concurrent_indexes_than_rejected_pool_all_complete() {
    const INDEXES: usize = 160; // Above40native slots +64pool slots +2cores.
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log, budget) = writer_fixture(root.path(), INDEXES).await;
    let config = log.config.clone();
    // Align real APPLY waiters, then release the fixture's capacity gate. No
    // raw holder remains during the progress interval being tested.
    let gates = [
        budget.acquire_writer().unwrap(),
        budget.acquire_writer().unwrap(),
    ];
    let tasks: Vec<_> = config
        .identities
        .keys()
        .map(|tenant| (tenant.clone(), enqueue_marker(&manager, tenant)))
        .collect();
    let contended = tokio::time::timeout(Duration::from_secs(5), async {
        while budget.writer_waiter_registration_count() < INDEXES as u64 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    drop(gates);
    let accepted = std::sync::Mutex::new(BTreeSet::new());
    let finished = wait_for_writes(&manager, &tasks, &accepted, Duration::from_secs(30)).await;
    let all_finished = finished
        .as_ref()
        .is_ok_and(|results| results.iter().all(Result::is_ok));
    if !all_finished {
        // A failed progress control must still release sleeping yielders and
        // leave proof of every observed durable success before it asserts RED.
        for handle in manager.write_task_handles.iter() {
            handle.value().abort();
        }
    }
    manager.graceful_shutdown().await;
    let accepted = accepted.into_inner().unwrap();
    assert_accepted_restored(&log, &accepted).await;
    assert!(
        contended,
        "all real APPLY waiters did not register at the gate"
    );
    assert!(
        all_finished,
        "concurrent writers failed to finish: {finished:?}"
    );
    assert_eq!(accepted.len(), INDEXES);
}

async fn stop_fixture_remote_workers(log: &HaLog) {
    // Native drain is not process shutdown. End the captured old generation's
    // uploader/trim owners before simulating its fresh-root restore.
    let contexts: Vec<_> = log
        .indexes
        .read()
        .unwrap()
        .values()
        .map(|upload| HaIndexContext {
            upload: Arc::clone(upload),
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), async {
        for context in contexts {
            super::stop_remote_workers(&context).await;
        }
    })
    .await
    .expect("fixture remote owners did not join before restore");
}

fn running_remote_workers(log: &HaLog) -> usize {
    log.indexes
        .read()
        .unwrap()
        .values()
        .map(|upload| {
            upload
                .workers
                .lock()
                .unwrap()
                .iter()
                .filter(|handle| !handle.is_finished())
                .count()
        })
        .sum()
}

pub(super) async fn writer_fixture(
    root: &Path,
    indexes: usize,
) -> (
    wiremock::MockServer,
    Arc<IndexManager>,
    Arc<HaLog>,
    Arc<MemoryBudget>,
) {
    let server = wiremock::MockServer::start().await;
    super::super::tests::mock_persistent_log(&server).await;
    let manager = IndexManager::new(root);
    let mut config = super::super::tests::config(&server.uri());
    config.identities = (0..indexes)
        .map(|n| (format!("busy-{n}"), format!("concurrent-history-{n}")))
        .collect();
    config.pipeline = true;
    config.ack_timeout = Duration::from_secs(30);
    config.io_timeout = Duration::from_secs(2);
    for tenant in config.identities.keys() {
        manager.create_tenant(tenant).unwrap();
    }
    manager.enable_ha_log(config.clone()).await.unwrap();
    let log = Arc::clone(manager.ha_log().unwrap());
    for tenant in config.identities.keys() {
        assert!(log.promote(&manager, tenant, 1).await.unwrap());
    }
    manager.drain_all_write_queues().await.unwrap();
    let budget = Arc::new(MemoryBudget::new(MemoryBudgetConfig {
        max_concurrent_writers: 2,
        ..Default::default()
    }));
    for tenant in config.identities.keys() {
        let index = crate::index::Index::open_with_budget(
            manager.base_path.join(tenant),
            Arc::clone(&budget),
        )
        .unwrap();
        manager.loaded.insert(tenant.clone(), Arc::new(index));
    }
    (server, manager, log, budget)
}

pub(super) fn enqueue_marker(manager: &IndexManager, tenant: &str) -> crate::types::TaskInfo {
    manager
        .add_documents(
            tenant,
            vec![Document::from_json(&serde_json::json!({
                "objectID":"one", "marker":tenant
            }))
            .unwrap()],
        )
        .unwrap()
}

pub(super) async fn wait_for_writes(
    manager: &IndexManager,
    tasks: &[(String, crate::types::TaskInfo)],
    accepted: &std::sync::Mutex<BTreeSet<String>>,
    limit: Duration,
) -> std::result::Result<Vec<Result<()>>, tokio::time::error::Elapsed> {
    tokio::time::timeout(
        limit,
        futures::future::join_all(tasks.iter().map(|(tenant, task)| async {
            let result = manager.wait_for_write_durable(&task.id).await;
            if result.is_ok() {
                accepted.lock().unwrap().insert(tenant.clone());
            }
            result
        })),
    )
    .await
}

pub(super) async fn assert_accepted_restored(log: &HaLog, accepted: &BTreeSet<String>) {
    stop_fixture_remote_workers(log).await;
    assert_eq!(
        running_remote_workers(log),
        0,
        "fresh restore still has old remote owners"
    );
    let config = log.config.clone();
    let fresh_root = tempfile::tempdir().unwrap();
    let fresh = IndexManager::new(fresh_root.path());
    for tenant in config.identities.keys() {
        fresh.create_tenant(tenant).unwrap();
    }
    fresh.enable_ha_log(config).await.unwrap();
    for tenant in accepted {
        assert_eq!(
            fresh
                .get_document(tenant, "one")
                .unwrap()
                .unwrap_or_else(|| panic!("accepted write lost for {tenant}"))
                .fields["marker"]
                .as_text(),
            Some(tenant.as_str()),
            "accepted write lost in fresh restore for {tenant}"
        );
    }
    fresh.graceful_shutdown().await;
    stop_fixture_remote_workers(fresh.ha_log().unwrap()).await;
    assert_eq!(
        running_remote_workers(fresh.ha_log().unwrap()),
        0,
        "fresh restore left its own remote workers running"
    );
}
