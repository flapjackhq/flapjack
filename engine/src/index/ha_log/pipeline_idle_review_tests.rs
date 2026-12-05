//! Review controls reuse native phase gates and the concurrent writer fixture.
use super::super::native_phase_test_gate::NativePhaseGate;
use super::concurrent_wake_tests::{
    assert_accepted_restored, enqueue_marker, wait_for_writes, writer_fixture,
};
use super::fairness_tests::wait_until;
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_apply_failure_wakes_parked_numbering_without_drain() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let mut gate = NativePhaseGate::new("docs", || {});
    let phase = gate.hook();
    let hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        "docs",
        Arc::new(move |tenant| {
            phase(tenant);
            panic!("APPLY failure after NUMBERING parked");
        }),
    );
    enqueue_marker(&manager, "docs");
    let reached = gate.reached().await;
    let parked = wait_until(|| context.idle_stage_observation().1[0]).await;
    let owner = manager
        .write_task_handles
        .get("docs")
        .unwrap()
        .value()
        .clone();
    gate.release();
    let ended =
        wait_until(|| owner.closed_ha_pipeline_generation() == Some(context.generation())).await;
    let held = context.pipeline_check().is_err();
    manager.graceful_shutdown().await;
    drop(hook);
    let fresh_root = tempfile::tempdir().unwrap();
    let fresh = IndexManager::new(fresh_root.path());
    fresh.create_tenant("docs").unwrap();
    fresh.enable_ha_log(log.config.clone()).await.unwrap();
    assert_eq!(
        fresh.get_document("docs", "seed").unwrap().unwrap().fields["marker"].as_text(),
        Some("kept")
    );
    fresh.graceful_shutdown().await;
    assert!(
        reached && parked,
        "APPLY was not gated while NUMBERING was parked"
    );
    assert!(
        held && ended,
        "APPLY failure needed input or drain to end NUMBERING"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_several_idle_holders_wake_for_more_waiters_than_slots() {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log, budget) = writer_fixture(root.path(), 5).await;
    let holders = ["busy-0", "busy-1"];
    for tenant in holders {
        let task = enqueue_marker(&manager, tenant);
        manager.wait_for_write_durable(&task.id).await.unwrap();
    }
    let contexts = holders.map(|tenant| log.index_context(tenant).unwrap());
    let parked = wait_until(|| {
        contexts
            .iter()
            .all(|ctx| ctx.idle_stage_observation().1 == [true, true])
    })
    .await;
    assert_eq!(
        budget.active_writers(),
        2,
        "idle holders released before waiters started"
    );
    let mut gates = holders.map(|tenant| NativePhaseGate::new(tenant, || {}));
    let _hooks: Vec<_> = holders
        .iter()
        .zip(&gates)
        .map(|(tenant, gate)| {
            crate::index::write_queue::set_tenant_writer_close_hook_for_test(tenant, gate.hook())
        })
        .collect();
    let before = budget.writer_waiter_registration_count();
    let tasks: Vec<_> = ["busy-2", "busy-3", "busy-4"]
        .into_iter()
        .map(|tenant| (tenant.to_owned(), enqueue_marker(&manager, tenant)))
        .collect();
    let woke = gates[0].reached().await && gates[1].reached().await;
    let registered = wait_until(|| budget.writer_waiter_registration_count() >= before + 3).await;
    for gate in &mut gates {
        gate.release();
    }
    let accepted = std::sync::Mutex::new(holders.map(str::to_owned).into_iter().collect());
    let result = wait_for_writes(&manager, &tasks, &accepted, Duration::from_secs(3)).await;
    let progressed = result
        .as_ref()
        .is_ok_and(|results| results.iter().all(Result::is_ok));
    if !progressed {
        for tenant in holders {
            manager.write_task_handles.get(tenant).unwrap().abort();
        }
    }
    manager.graceful_shutdown().await;
    assert_accepted_restored(log.config.clone(), &accepted.into_inner().unwrap()).await;
    assert!(
        parked && registered,
        "fixture missed parked holders or three registered waiters"
    );
    assert!(
        woke && progressed,
        "idle holders needed another input to free capacity: {result:?}"
    );
}
