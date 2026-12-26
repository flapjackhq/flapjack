use super::*;
use serde_json::json;

const PREFIX: &str = "0123456789abcdef0123456789abcde0_";

fn fixture() -> (tempfile::TempDir, Arc<AnalyticsCollector>, String, i64) {
    let root = tempfile::TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 100_000,
        retention_days: 90,
    });
    let index = format!("{PREFIX}products");
    let now = chrono::Utc::now().timestamp_millis();
    for token in ["target", "neighbor"] {
        let mut event: InsightEvent = serde_json::from_value(json!({
            "eventType":"view", "eventName":"Viewed", "index":index,
            "userToken":token, "objectIDs":[token], "timestamp":now
        }))
        .unwrap();
        event.received_at_ms = Some(now);
        collector.record_insight(event);
    }
    collector.flush_all();
    (root, collector, index, now)
}

#[test]
fn failed_committed_erase_refuses_unidentified_retired_event_data() {
    let (_root, collector, index, cutoff) = fixture();
    let quarantine = collector.config.index_deletion_quarantine_path(&index);
    collector.stage_index_deletion(&index, &quarantine).unwrap();
    assert_eq!(
        collector.event_indexes_for_prefix(PREFIX).unwrap(),
        vec![index.clone()],
        "Check omitted the named parked index"
    );
    collector.retire_index_memory(&index).unwrap();
    let retired = collector
        .retire_staged_index_deletion(&index)
        .unwrap()
        .unwrap();
    collector.fail_next_quarantine_remove_for_test();
    assert!(collector.erase_retired_index_deletion(&retired).is_err());
    assert_eq!(
        collector.event_indexes_for_prefix(PREFIX).unwrap_err(),
        PARKED_EVENTS_UNRESOLVED,
        "Check must refuse an anonymous retired event tree"
    );
    assert_eq!(
        collector
            .purge_user_token_before_where_index("target", cutoff, &|_| true)
            .unwrap_err(),
        PARKED_EVENTS_UNRESOLVED,
        "Apply acknowledged files left by failed erasure"
    );
    assert!(
        !writer::collect_parquet_files(&retired).unwrap().is_empty(),
        "token deletion must not erase lifecycle-owned parked trees"
    );
    collector.erase_retired_index_deletion(&retired).unwrap();
    assert!(collector
        .event_indexes_for_prefix(PREFIX)
        .unwrap()
        .is_empty());
    collector
        .purge_user_token_before_where_index("target", cutoff, &|_| true)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_deletion_is_not_erased_and_rollback_during_apply_restores_then_purges() {
    let (_root, collector, index, cutoff) = fixture();
    let quarantine = collector.config.index_deletion_quarantine_path(&index);
    collector.stage_index_deletion(&index, &quarantine).unwrap();
    let before = writer::collect_parquet_files(&quarantine)
        .unwrap()
        .into_iter()
        .map(|p| (p.clone(), std::fs::read(p).unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        collector
            .purge_user_token_before_where_index("target", cutoff, &|name| name == index)
            .unwrap_err(),
        PARKED_EVENTS_UNRESOLVED,
        "Apply must refuse a rollback-capable parked tree"
    );
    for (path, bytes) in &before {
        assert_eq!(
            std::fs::read(path).unwrap(),
            *bytes,
            "Apply changed a tree rollback may restore"
        );
    }
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(std::sync::Barrier::new(2));
    let signal = Arc::clone(&entered);
    let wait = Arc::clone(&release);
    collector.set_insight_hook_for_test(
        true,
        Arc::new(move || {
            signal.notify_one();
            wait.wait();
        }),
    );
    let applying = Arc::clone(&collector);
    let selected = index.clone();
    let task = tokio::task::spawn_blocking(move || {
        applying.purge_user_token_before_where_index("target", cutoff, &|name| name == selected)
    });
    entered.notified().await;
    collector
        .rollback_index_deletion(&index, &quarantine)
        .unwrap();
    release.wait();
    assert!(task.await.unwrap().unwrap() > 0);
    let rows = crate::analytics::AnalyticsQueryEngine::new(collector.config.clone())
        .query_events(&index, "SELECT user_token FROM events")
        .await
        .unwrap();
    assert_eq!(
        rows,
        vec![json!({"user_token":"neighbor"})],
        "rollback restored an erased token or lost its neighbor"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_apply_blocks_stage_rollback_and_retirement_until_release() {
    use std::sync::mpsc;
    use std::time::Duration;
    for operation in ["stage", "rollback", "retire"] {
        let (_root, collector, index, cutoff) = fixture();
        let quarantine = collector.config.index_deletion_quarantine_path(&index);
        if operation != "stage" {
            collector.stage_index_deletion(&index, &quarantine).unwrap();
        }
        let (entered, inside) = mpsc::channel();
        let release = Arc::new(std::sync::Barrier::new(2));
        let wait = Arc::clone(&release);
        *collector.insight_purge_locked_hook.lock().unwrap() = Some(Arc::new(move || {
            entered.send(()).unwrap();
            wait.wait();
        }));
        let applying = Arc::clone(&collector);
        let selected = index.clone();
        let apply = std::thread::spawn(move || {
            applying.purge_user_token_before_where_index("target", cutoff, &|name| name == selected)
        });
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        let (starting, started) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let moving = Arc::clone(&collector);
        let selected = index.clone();
        let parked = quarantine.clone();
        let mover = std::thread::spawn(move || {
            starting.send(()).unwrap();
            let result = match operation {
                "stage" => moving.stage_index_deletion(&selected, &parked),
                "rollback" => moving.rollback_index_deletion(&selected, &parked),
                _ => moving.retire_staged_index_deletion(&selected).map(|_| ()),
            };
            finished.send(()).unwrap();
            result
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let completed_early = done.recv_timeout(Duration::from_millis(250)).is_ok();
        let canonical = collector.config.target_artifact_paths(&index).index_root;
        let unchanged = if operation == "stage" {
            canonical.exists() && !quarantine.exists()
        } else {
            !canonical.exists() && quarantine.exists()
        };
        release.wait();
        let result = apply.join().unwrap();
        mover.join().unwrap().unwrap();
        assert!(
            !completed_early && unchanged,
            "{operation} moved files while Apply held the protected snapshot"
        );
        if operation == "stage" {
            assert!(result.unwrap() > 0);
            collector
                .rollback_index_deletion(&index, &quarantine)
                .unwrap();
            let rows = crate::analytics::AnalyticsQueryEngine::new(collector.config.clone())
                .query_events(&index, "SELECT user_token FROM events")
                .await
                .unwrap();
            assert_eq!(rows, vec![json!({"user_token":"neighbor"})]);
        } else {
            assert_eq!(result.unwrap_err(), PARKED_EVENTS_UNRESOLVED);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_stage_keeps_ownership_until_its_move_before_apply_enters() {
    use std::sync::mpsc;
    use std::time::Duration;
    let (_root, collector, index, cutoff) = fixture();
    let reader = mutation::hold_index_read_for_test(&collector.config, &index)
        .await
        .unwrap();
    let moving = Arc::clone(&collector);
    let selected = index.clone();
    let mover = std::thread::spawn(move || {
        moving.stage_index_deletion(
            &selected,
            &moving.config.index_deletion_quarantine_path(&selected),
        )
    });
    let queued = tokio::time::timeout(Duration::from_secs(5), async {
        while mutation::operation_counts_for_test(&collector.config, &index).1 == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !queued {
        drop(reader);
        mover.join().unwrap().unwrap();
        panic!("stage did not reach its movement admission");
    }
    let (entered, inside) = mpsc::channel();
    *collector.insight_purge_locked_hook.lock().unwrap() = Some(Arc::new(move || {
        entered.send(()).unwrap();
    }));
    let applying = Arc::clone(&collector);
    let selected = index.clone();
    let apply = std::thread::spawn(move || {
        applying.purge_user_token_before_where_index("target", cutoff, &|name| name == selected)
    });
    let entered_early = inside.recv_timeout(Duration::from_millis(250)).is_ok();
    drop(reader);
    mover.join().unwrap().unwrap();
    let result = apply.join().unwrap();
    assert!(
        !entered_early,
        "stage released ownership between its memory fence and filesystem move"
    );
    assert_eq!(result.unwrap_err(), PARKED_EVENTS_UNRESOLVED);
}
