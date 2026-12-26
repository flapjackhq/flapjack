use super::*;
use crate::analytics::{AnalyticsCollector, AnalyticsQueryEngine};
use crate::index::utils::{fail_next_directory_sync_for_test, DirectorySyncFaultPoint};
use serde_json::json;
use tempfile::TempDir;

const PREFIX: &str = "0123456789abcdef0123456789abcde0_";
const OTHER: &str = "0123456789abcdef0123456789abcde1_other";

fn config(root: &TempDir) -> AnalyticsConfig {
    AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 100_000,
        retention_days: 90,
    }
}
fn batch(index: &str) -> RecordBatch {
    let events: Vec<InsightEvent> = serde_json::from_value(json!([
        {"eventType":"view","eventName":"Viewed","index":index,"userToken":"target","objectIDs":["a"]},
        {"eventType":"view","eventName":"Viewed","index":index,"userToken":"neighbor","objectIDs":["b"]}
    ])).unwrap();
    insight_events_to_batch(&events, &insight_event_schema()).unwrap()
}
fn abandoned(config: &AnalyticsConfig, index: &str) -> PathBuf {
    let destination = insight_batch_path(&config.events_dir(index)).unwrap();
    let batch = batch(index);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::index::utils::atomic_write_stream(
            &destination,
            |file| {
                write_parquet_batches(file, batch.schema(), &[batch]).map_err(std::io::Error::other)
            },
            |_| panic!("injected crash after payload sync, before rename"),
        )
    }));
    assert!(result.is_err());
    fs::read_dir(destination.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".tmp.")
        })
        .unwrap()
}

#[tokio::test]
async fn abandoned_writer_temporary_is_discovered_and_erased_only_in_selected_index() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let selected = format!("{PREFIX}deleted");
    let orphan = abandoned(&config, &selected);
    let other = abandoned(&config, OTHER);
    let unknown = orphan
        .parent()
        .unwrap()
        .join(".tmp.events_not_this_writer.parquet.1.2.3.tmp");
    fs::copy(&orphan, &unknown).unwrap();
    let unknown_bytes = fs::read(&unknown).unwrap();
    let other_bytes = fs::read(&other).unwrap();
    let collector = AnalyticsCollector::new(config.clone());
    assert!(
        AnalyticsQueryEngine::new(config.clone())
            .query_events(&selected, "SELECT * FROM events")
            .await
            .unwrap()
            .is_empty(),
        "an abandoned temporary must never be query-readable"
    );
    assert_eq!(
        collector.event_indexes_for_prefix(PREFIX).unwrap(),
        vec![selected.clone()],
        "Check must discover an index containing only abandoned event bytes"
    );
    collector
        .purge_user_token_before_where_index("target", 1, &|index| index == selected)
        .unwrap();
    assert!(
        !orphan.exists(),
        "Apply acknowledged an abandoned event temporary"
    );
    assert!(
        fs::read(&unknown).unwrap() == unknown_bytes,
        "cleanup changed a name not owned by the event writer"
    );
    assert!(
        fs::read(&other).unwrap() == other_bytes,
        "cleanup crossed the selected index scope"
    );
    assert!(collector
        .event_indexes_for_prefix(PREFIX)
        .unwrap()
        .is_empty());
}

#[test]
fn temporary_matcher_refuses_near_matches_and_noncanonical_numbers() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let orphan = abandoned(&config, "docs");
    assert!(is_event_temporary(&orphan));
    for name in [
        ".tmp.events_1_2_3.parquet.4.5.6.tmp",
        ".tmp.events_-1_2_0.parquet.4.5.0.tmp",
    ] {
        assert!(
            is_event_temporary(Path::new(name)),
            "canonical writer name was refused: {name}"
        );
    }
    for name in [
        ".tmp.events_fake.parquet.4.5.6.tmp",
        ".tmp.events_01_2_3.parquet.4.5.6.tmp",
        ".tmp.events_1_2_3.parquet.4.5.6.tmp.bak",
        ".tmp.events_1_2_3.parquet.4.5.tmp",
        ".tmp.searches_1_2_3.parquet.4.5.6.tmp",
        ".tmp.events_1_4294967296_3.parquet.4.5.6.tmp",
        ".tmp.events_1_2_3.parquet.4.5.18446744073709551616.tmp",
    ] {
        assert!(
            !is_event_temporary(Path::new(name)),
            "cleanup matched another writer's name: {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_writer_named_symlink_is_never_removed_or_followed() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let orphan = abandoned(&config, "docs");
    let outside = root.path().join("outside");
    fs::write(&outside, b"keep").unwrap();
    fs::remove_file(&orphan).unwrap();
    std::os::unix::fs::symlink(&outside, &orphan).unwrap();
    let collector = AnalyticsCollector::new(config);
    assert!(collector
        .purge_user_token_before_where_index("target", 1, &|_| true)
        .is_err());
    assert!(fs::symlink_metadata(orphan)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(outside).unwrap(), b"keep");
}

#[test]
fn unlink_sync_failure_is_retried_even_when_the_directory_is_empty() {
    for temporary in [false, true] {
        let root = TempDir::new().unwrap();
        let config = config(&root);
        let path = if temporary {
            abandoned(&config, "docs")
        } else {
            let path = insight_batch_path(&config.events_dir("docs")).unwrap();
            let mut event:InsightEvent=serde_json::from_value(json!({"eventType":"view","eventName":"Viewed","index":"docs","userToken":"target","objectIDs":["a"]})).unwrap();
            event.received_at_ms = Some(1);
            write_parquet_file_atomic(
                &path,
                insight_events_to_batch(&[event], &insight_event_schema()).unwrap(),
            )
            .unwrap();
            path
        };
        let parent = path.parent().unwrap().to_path_buf();
        let collector = AnalyticsCollector::new(config);
        for _ in 0..2 {
            let fault = fail_next_directory_sync_for_test(&parent, DirectorySyncFaultPoint::Sync);
            assert!(
                collector
                    .purge_user_token_before_where_index("target", 1, &|_| true)
                    .is_err(),
                "Apply must not acknowledge an unsynced unlink, including an empty retry"
            );
            assert!(
                fault.was_triggered(),
                "retry skipped the changed directory because no files remained"
            );
            assert!(
                !path.exists(),
                "the test must reach the failure after unlink"
            );
        }
        assert_eq!(
            collector
                .purge_user_token_before_where_index("target", 1, &|_| true)
                .unwrap(),
            0
        );
    }
}

#[test]
fn temporary_only_parked_trees_are_discovered_and_never_cleaned_by_apply() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let index = format!("{PREFIX}parked");
    let orphan = abandoned(&config, &index);
    let collector = AnalyticsCollector::new(config.clone());
    let quarantine = config.index_deletion_quarantine_path(&index);
    collector.stage_index_deletion(&index, &quarantine).unwrap();
    assert_eq!(
        collector.event_indexes_for_prefix(PREFIX).unwrap(),
        vec![index.clone()]
    );
    assert!(
        collector
            .purge_user_token_before_where_index("target", 1, &|_| true)
            .is_err(),
        "Apply ignored a temporary-only parked tree"
    );
    assert!(!orphan.exists());
    let parked = collect_event_artifacts(&quarantine).unwrap();
    assert_eq!(parked.len(), 1);
    collector.retire_index_memory(&index).unwrap();
    collector.retire_staged_index_deletion(&index).unwrap();
    assert!(
        collector.event_indexes_for_prefix(PREFIX).is_err(),
        "anonymous retired temporaries must not disappear from discovery"
    );
}
