//! Canonical holds must wake an idle pipeline without another write or waiter.
use super::*;
use crate::index::memory::{MemoryBudget, MemoryBudgetConfig};

enum Stop {
    ContextHold,
    FencingHold,
    Cancel,
}

async fn idle_holder_closes_after_external_hold(stop: Stop) {
    let _credentials = super::super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::super::tests::capture_writer_fixture(root.path()).await;
    manager.drain_all_write_queues().await.unwrap();
    let budget = Arc::new(MemoryBudget::new(MemoryBudgetConfig {
        max_concurrent_writers: 1,
        ..Default::default()
    }));
    let index =
        crate::index::Index::open_with_budget(manager.base_path.join("docs"), Arc::clone(&budget))
            .unwrap();
    manager.loaded.insert("docs".into(), Arc::new(index));
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":"idle-holder", "marker":"accepted-before-hold"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let context = log.index_context("docs").unwrap();
    let owner = manager
        .write_task_handles
        .get("docs")
        .unwrap()
        .value()
        .clone();
    assert_eq!(budget.active_writers(), 1);
    // Observe Pending from both actual receive futures, not a guessed nap.
    let parked = tokio::time::timeout(Duration::from_secs(2), async {
        while context.idle_stage_observation().1 != [true, true] {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let before = context.idle_stage_observation().0;
    // Measurement window, not a correctness timeout: a restored5ms poll makes
    // dozens of stage polls here, even when no operation or hold is pending.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let after = context.idle_stage_observation().0;
    match stop {
        Stop::FencingHold => {
            super::super::fencing::hold(&context.upload, "external fencing hold control")
        }
        Stop::ContextHold => context.hold("external context hold control"),
        Stop::Cancel => owner.abort(),
    }
    let closed_without_other_event = tokio::time::timeout(Duration::from_secs(2), async {
        while owner.closed_ha_pipeline_generation() != Some(context.generation())
            || budget.active_writers() != 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // Clean up even on RED, and prove the accepted state before the resource
    // assertion so a lost write cannot be hidden by the intended failure.
    manager.graceful_shutdown().await;
    let fresh_root = tempfile::tempdir().unwrap();
    let fresh = IndexManager::new(fresh_root.path());
    fresh.create_tenant("docs").unwrap();
    fresh.enable_ha_log(log.config.clone()).await.unwrap();
    for (id, marker) in [("seed", "kept"), ("idle-holder", "accepted-before-hold")] {
        assert_eq!(
            fresh.get_document("docs", id).unwrap().unwrap().fields["marker"].as_text(),
            Some(marker)
        );
    }
    fresh.graceful_shutdown().await;
    assert!(parked, "both actual receive futures did not park");
    assert!(
        (0..2).all(|stage| after[stage] - before[stage] <= 3),
        "idle stages were polled without an event: before={before:?}, after={after:?}"
    );
    assert!(
        closed_without_other_event,
        "external hold did not close its captured generation and release native capacity"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_idle_receivers_do_not_poll_and_context_hold_closes_owner() {
    idle_holder_closes_after_external_hold(Stop::ContextHold).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_idle_fencing_hold_closes_captured_native_owner() {
    idle_holder_closes_after_external_hold(Stop::FencingHold).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_idle_cancellation_closes_captured_native_owner() {
    idle_holder_closes_after_external_hold(Stop::Cancel).await;
}
