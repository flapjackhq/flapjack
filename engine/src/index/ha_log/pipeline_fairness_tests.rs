//! A ready APPLY backlog must not starve a different index's native writer.
use super::*;
use crate::index::memory::{MemoryBudget, MemoryBudgetConfig};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

const BUSY: &str = "pipeline-fair-busy";

#[derive(Default)]
struct FirstCommitGate {
    entered: AtomicUsize,
    released: Mutex<bool>,
    changed: Condvar,
    expired: AtomicBool,
    second_saw_other_success: AtomicBool,
}

impl FirstCommitGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let (_released, timed) = self
            .changed
            .wait_timeout_while(
                self.released.lock().unwrap(),
                Duration::from_secs(5),
                |released| !*released,
            )
            .unwrap();
        self.expired.store(timed.timed_out(), Ordering::Release);
    }
}

fn use_private_budget(manager: &IndexManager, tenant: &str, budget: Arc<MemoryBudget>) {
    let index =
        crate::index::Index::open_with_budget(manager.base_path.join(tenant), budget).unwrap();
    manager.loaded.insert(tenant.into(), Arc::new(index));
}

pub(super) async fn wait_until(mut ready: impl FnMut() -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_busy_apply_yields_before_its_next_ready_group_to_ordinary_index() {
    busy_apply_yields(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_busy_apply_yields_before_its_next_ready_group_to_ha_index() {
    busy_apply_yields(true).await;
}

async fn assert_reopened_busy_documents(root: &Path, config: HaLogConfig) {
    let reopened = IndexManager::new(root);
    reopened.enable_ha_log(config).await.unwrap();
    for id in std::iter::once("seed".into())
        .chain(std::iter::once("first-busy".into()))
        .chain((0..64).map(|id| format!("backlog-{id}")))
    {
        assert!(
            reopened.get_document(BUSY, &id).unwrap().is_some(),
            "accepted {id} missing after restart"
        );
    }
    reopened.graceful_shutdown().await;
}

async fn both_apply_owners_complete(
    manager: &IndexManager,
    tasks: &[crate::types::TaskInfo],
    other: &IndexManager,
    waiting: &str,
) -> bool {
    wait_until(|| {
        tasks.iter().all(|task| {
            manager.get_task(&task.id).unwrap().status == crate::types::TaskStatus::Succeeded
        }) && other.get_task(waiting).unwrap().status == crate::types::TaskStatus::Succeeded
    })
    .await
}

async fn busy_apply_yields(ha_waiter: bool) {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let _server = wiremock::MockServer::start().await;
    super::super::tests::mock_persistent_log(&_server).await;
    let manager = IndexManager::new(root.path());
    manager.create_tenant(BUSY).unwrap();
    let mut config = super::super::tests::config(&_server.uri());
    config.identities =
        std::collections::BTreeMap::from([(BUSY.into(), "unique-fair-busy".into())]);
    config.io_timeout = Duration::from_secs(2);
    config.ack_timeout = Duration::from_secs(5);
    config.pipeline = pipeline_from_env().unwrap();
    manager.enable_ha_log(config).await.unwrap();
    let log = Arc::clone(manager.ha_log().unwrap());
    assert!(log.promote(&manager, BUSY, 1).await.unwrap());
    manager
        .add_documents_durable(
            BUSY,
            vec![Document::from_json(&serde_json::json!({
                "objectID":"seed", "marker":"kept"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let other_root = tempfile::tempdir().unwrap();
    let other = IndexManager::new(other_root.path());
    other.create_tenant("waiting").unwrap();
    // Isolate actual queue writers from unrelated tests' global budget.
    let budget = Arc::new(MemoryBudget::new(MemoryBudgetConfig {
        max_concurrent_writers: 1,
        ..Default::default()
    }));
    use_private_budget(&manager, BUSY, Arc::clone(&budget));
    use_private_budget(&other, "waiting", Arc::clone(&budget));
    if ha_waiter {
        let mut config = log.config.clone();
        config.identities =
            std::collections::BTreeMap::from([("waiting".into(), "unique-waiting".into())]);
        other.enable_ha_log(config).await.unwrap();
        assert!(other
            .ha_log()
            .unwrap()
            .promote(&other, "waiting", 1)
            .await
            .unwrap());
    }
    let oplog = manager.get_existing_oplog(BUSY).unwrap().unwrap();
    let baseline = oplog.current_seq();
    crate::index::write_queue::clear_writer_lifecycle_test_events_for_tenant(BUSY);
    let gate = Arc::new(FirstCommitGate::default());
    let other_task = Arc::new(OnceLock::<String>::new());
    let hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(BUSY, {
        let gate = Arc::clone(&gate);
        let other = Arc::downgrade(&other);
        let other_task = Arc::clone(&other_task);
        Arc::new(move |_| match gate.entered.fetch_add(1, Ordering::AcqRel) {
            0 => gate.wait(),
            1 => {
                let success = other
                    .upgrade()
                    .zip(other_task.get())
                    .is_some_and(|(manager, id)| {
                        manager
                            .get_task(id)
                            .is_ok_and(|task| task.status == TaskStatus::Succeeded)
                    });
                gate.second_saw_other_success
                    .store(success, Ordering::Release);
            }
            _ => (),
        })
    });
    let add = |id: &str| {
        manager
            .add_documents(
                BUSY,
                vec![Document::from_json(&serde_json::json!({
                    "objectID":id,"marker":"retained"
                }))
                .unwrap()],
            )
            .unwrap()
    };
    let mut tasks = vec![add("first-busy")];
    let blocked = wait_until(|| gate.entered.load(Ordering::Acquire) != 0).await;
    let registrations = budget.writer_waiter_registration_count();
    let waiting = other
        .add_documents(
            "waiting",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"other-progress","marker":"retained"
            }))
            .unwrap()],
        )
        .unwrap();
    other_task.set(waiting.id.clone()).unwrap();
    let contended = wait_until(|| budget.writer_waiter_registration_count() > registrations).await;
    tasks.push(
        manager
            .add_documents(
                BUSY,
                (0..64)
                    .map(|id| {
                        Document::from_json(&serde_json::json!({
                            "objectID":format!("backlog-{id}"), "marker":"retained"
                        }))
                        .unwrap()
                    })
                    .collect(),
            )
            .unwrap(),
    );
    // One queued task with 64 rows cannot fill the bounded APPLY channel.
    // Observe the real send, rather than inferring it from allocated rows.
    let ready_backlog = wait_until(|| {
        oplog.current_seq() == baseline + 65
            && crate::index::write_queue::writer_lifecycle_test_events(BUSY)
                .iter()
                .filter(|event| event.phase == "ha_apply_queued")
                .count()
                >= 2
    })
    .await;
    gate.release();
    for task in &tasks {
        manager.wait_for_write_durable(&task.id).await.unwrap();
    }
    other.wait_for_write_durable(&waiting.id).await.unwrap();
    // Acknowledgement is S3 coverage; keep the counted hook until both
    // actual APPLY owners have completed the work whose fairness we assert.
    let all_applied = both_apply_owners_complete(&manager, &tasks, &other, &waiting.id).await;
    drop(hook);
    manager.graceful_shutdown().await;
    other.graceful_shutdown().await;
    let config = log.config.clone();
    drop(oplog);
    drop(log);
    drop(manager);
    assert_reopened_busy_documents(root.path(), config).await;
    assert_fair_apply_outcome(&gate, all_applied, blocked, contended, ready_backlog);
}

fn assert_fair_apply_outcome(
    gate: &FirstCommitGate,
    all_applied: bool,
    blocked: bool,
    contended: bool,
    ready_backlog: bool,
) {
    assert!(
        all_applied,
        "both APPLY owners must complete before removing the hook"
    );
    assert!(
        blocked && contended && ready_backlog,
        "fixture did not establish first commit, real waiter and ready backlog"
    );
    assert!(
        !gate.expired.load(Ordering::Acquire),
        "first commit gate expired"
    );
    assert!(
        gate.entered.load(Ordering::Acquire) >= 2,
        "no second APPLY group"
    );
    assert!(
        gate.second_saw_other_success.load(Ordering::Acquire),
        "busy HA APPLY kept its writer across a ready group while another index waited"
    );
}
