use super::*;
use crate::analytics::{AnalyticsCollector, AnalyticsQueryEngine};
use serde_json::json;
use tempfile::TempDir;

fn config(root: &TempDir) -> AnalyticsConfig {
    AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 100_000,
        retention_days: 90,
    }
}

fn event(
    index: &str,
    token: &str,
    object: &str,
    receipt: Option<i64>,
    timestamp: i64,
) -> InsightEvent {
    let mut event: InsightEvent = serde_json::from_value(json!({"eventType":"view","eventName":"Viewed","index":index,"userToken":token,"objectIDs":[object],"timestamp":timestamp})).unwrap();
    event.received_at_ms = receipt;
    event
}

async fn objects(config: AnalyticsConfig, index: &str) -> Vec<serde_json::Value> {
    AnalyticsQueryEngine::new(config)
        .query_events(
            index,
            "SELECT user_token, object_ids FROM events ORDER BY object_ids",
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn cutoff_uses_receipt_for_persisted_and_buffered_events_and_exact_indexes() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let collector = AnalyticsCollector::new(config.clone());
    let cutoff = chrono::Utc::now().timestamp_millis() - 10;
    let mut authenticated = event(
        "products",
        "anonymous",
        "old-authenticated",
        Some(cutoff),
        cutoff + 10_000,
    );
    authenticated.authenticated_user_token = Some("target".to_owned());
    collector.record_insight(authenticated.clone());
    for event in [
        event(
            "products",
            "target",
            "old-persisted",
            Some(cutoff),
            cutoff + 10_000,
        ),
        event(
            "products",
            "target",
            "new-persisted",
            Some(cutoff + 1),
            cutoff - 10_000,
        ),
        event("products", "neighbor", "neighbor", Some(cutoff - 1), cutoff),
        event("other", "target", "other-index", Some(cutoff - 1), cutoff),
    ] {
        collector.record_insight(event);
    }
    collector.flush_all();
    collector.record_insight(authenticated);
    collector.record_insight(event(
        "products",
        "target",
        "old-buffered",
        Some(cutoff - 1),
        cutoff + 10_000,
    ));
    collector.record_insight(event(
        "products",
        "target",
        "new-buffered",
        Some(cutoff + 1),
        cutoff - 10_000,
    ));
    collector
        .purge_user_token_before_where_index("target", cutoff, &|index| index == "products")
        .unwrap();
    collector.flush_all();
    let rows = objects(config.clone(), "products").await;
    assert_eq!(
        rows.iter()
            .map(|row| row["object_ids"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "[\"neighbor\"]",
            "[\"new-buffered\"]",
            "[\"new-persisted\"]"
        ],
        "receipt boundary must win over customer timestamps"
    );
    assert_eq!(
        objects(config, "other").await.len(),
        1,
        "another customer's physical index must survive"
    );
}

#[tokio::test]
async fn legacy_rows_without_receipt_are_deleted_and_repeat_rechecks_late_rows() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let collector = AnalyticsCollector::new(config.clone());
    let cutoff = chrono::Utc::now().timestamp_millis();
    let batch = insight_events_to_batch(
        &[
            event("products", "target", "legacy", None, cutoff + 99_000),
            event("products", "neighbor", "kept", None, cutoff),
        ],
        &insight_event_schema(),
    )
    .unwrap();
    let old_fields: Vec<_> = batch.schema().fields().iter().take(13).cloned().collect();
    let old_columns = batch.columns()[..13].to_vec();
    let batch = RecordBatch::try_new(
        Arc::new(arrow::datatypes::Schema::new(old_fields)),
        old_columns,
    )
    .unwrap();
    assert_eq!(
        batch.num_columns(),
        13,
        "legacy fixture must use the 1.0.41 schema"
    );
    let dir = config.events_dir("products");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("legacy.parquet");
    write_parquet_file_atomic(&path, batch).unwrap();
    collector
        .purge_user_token_before_where_index("target", cutoff, &|_| true)
        .unwrap();
    assert_eq!(
        objects(config.clone(), "products").await.len(),
        1,
        "a legacy row must not be spared by its future customer timestamp"
    );
    let before_repeat = fs::read(&path).unwrap();
    collector
        .purge_user_token_before_where_index("target", cutoff, &|_| true)
        .unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        before_repeat,
        "repeated deletion changed retained rows"
    );
    let late = insight_events_to_batch(
        &[
            event(
                "products",
                "target",
                "late-old-receipt",
                Some(cutoff),
                cutoff,
            ),
            event("products", "neighbor", "kept", Some(cutoff), cutoff),
        ],
        &insight_event_schema(),
    )
    .unwrap();
    write_parquet_file_atomic(&path, late).unwrap();
    collector
        .purge_user_token_before_where_index("target", cutoff, &|_| true)
        .unwrap();
    assert_eq!(objects(config, "products").await.len(), 1);
}

#[tokio::test]
async fn receipt_is_private_and_native_admission_stamps_it() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let collector = AnalyticsCollector::new(config.clone());
    let event: InsightEvent=serde_json::from_value(json!({"eventType":"view","eventName":"Viewed","index":"products","userToken":"target","objectIDs":["a"],"receivedAtMs":1})).unwrap();
    assert_eq!(
        event.received_at_ms, None,
        "customer input must not assign the private receipt clock"
    );
    let before = chrono::Utc::now().timestamp_millis();
    collector.record_insight(event);
    collector.flush_all();
    let rows = AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT received_at_ms FROM events")
        .await
        .unwrap();
    let receipt = rows[0]["received_at_ms"].as_i64().unwrap();
    assert!(
        receipt >= before && receipt <= chrono::Utc::now().timestamp_millis(),
        "native event receipt must use the engine clock"
    );
}

#[tokio::test]
async fn previous_schema_registration_reads_mixed_receipt_files() {
    use arrow::datatypes::{DataType, Field, Schema};
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let frozen = Arc::new(Schema::new(vec![
        Field::new("timestamp_ms", DataType::Int64, false),
        Field::new("event_type", DataType::Utf8, false),
        Field::new("event_subtype", DataType::Utf8, true),
        Field::new("event_name", DataType::Utf8, false),
        Field::new("index_name", DataType::Utf8, false),
        Field::new("user_token", DataType::Utf8, false),
        Field::new("authenticated_user_token", DataType::Utf8, true),
        Field::new("query_id", DataType::Utf8, true),
        Field::new("object_ids", DataType::Utf8, false),
        Field::new("positions", DataType::Utf8, true),
        Field::new("value", DataType::Float64, true),
        Field::new("currency", DataType::Utf8, true),
        Field::new("interleaving_team", DataType::Utf8, true),
    ]));
    let mut purchase = event("products", "target", "a", Some(123), 100);
    purchase.value = Some(42.5);
    let dir = config.events_dir("products");
    fs::create_dir_all(&dir).unwrap();
    write_parquet_file_atomic(
        &dir.join("new.parquet"),
        insight_events_to_batch(&[purchase], &insight_event_schema()).unwrap(),
    )
    .unwrap();
    let mut legacy = event("products", "neighbor", "b", None, 99);
    legacy.value = Some(7.0);
    let batch = insight_events_to_batch(&[legacy], &insight_event_schema()).unwrap();
    let legacy = RecordBatch::try_new(Arc::clone(&frozen), batch.columns()[..13].to_vec()).unwrap();
    write_parquet_file_atomic(&dir.join("old.parquet"), legacy).unwrap();
    let old = AnalyticsQueryEngine::new(config.clone()).with_frozen_event_schema(frozen);
    let rows = old
        .query_events(
            "products",
            "SELECT user_token, object_ids, value FROM events ORDER BY object_ids",
        )
        .await
        .unwrap();
    assert_eq!(
        rows,
        vec![
            json!({"user_token":"target","object_ids":"[\"a\"]","value":42.5}),
            json!({"user_token":"neighbor","object_ids":"[\"b\"]","value":7.0})
        ],
        "the frozen old registration must read new and old files together"
    );
    assert!(
        old.query_events("products", "SELECT received_at_ms FROM events")
            .await
            .is_err(),
        "old registration must use its frozen schema, not infer new fields"
    );
    let current = AnalyticsQueryEngine::new(config)
        .query_events(
            "products",
            "SELECT received_at_ms FROM events ORDER BY object_ids",
        )
        .await
        .unwrap();
    assert_eq!(
        current,
        vec![
            json!({"received_at_ms":123}),
            json!({"received_at_ms":null})
        ],
        "receipt storage or mixed-file compatibility is broken"
    );
}

#[test]
fn discovery_includes_deleted_disk_indexes_and_buffered_indexes_for_exact_prefix() {
    let root = TempDir::new().unwrap();
    let config = config(&root);
    let collector = AnalyticsCollector::new(config.clone());
    let prefix = "0123456789abcdef0123456789abcde0_";
    let other = "0123456789abcdef0123456789abcde1_";
    let deleted = format!("{prefix}deleted");
    let buffered = format!("{prefix}buffered");
    let tenant_root = root.path().join("tenants");
    fs::create_dir_all(tenant_root.join(&buffered)).unwrap();
    collector.bind_index_data_dir(tenant_root.clone());
    flush_insight_events(
        &[event(&deleted, "target", "legacy", None, 1)],
        &config.events_dir(&deleted),
    )
    .unwrap();
    flush_insight_events(
        &[event(
            &format!("{other}deleted"),
            "target",
            "other",
            None,
            1,
        )],
        &config.events_dir(&format!("{other}deleted")),
    )
    .unwrap();
    collector.record_insight(event(&buffered, "target", "buffered", None, 1));
    fs::create_dir_all(config.searches_dir(&format!("{prefix}search-only"))).unwrap();
    fs::create_dir_all(config.events_dir(&format!("{prefix}empty"))).unwrap();
    assert!(
        !tenant_root.join(&deleted).exists(),
        "fixture must have no live deleted index"
    );
    assert!(
        !config.events_dir(&buffered).exists(),
        "fixture must exercise memory-only discovery"
    );
    assert_eq!(collector.event_indexes_for_prefix(prefix).unwrap(), vec![buffered.clone(), deleted.clone()], "discovery must include orphaned event data and memory, without crossing the last prefix digit");
    assert_eq!(
        collector.event_indexes_for_prefix(other).unwrap(),
        vec![format!("{other}deleted")]
    );
    collector
        .purge_user_token_before_where_index("target", 1, &|index| index == deleted)
        .unwrap();
    assert_eq!(
        collector.event_indexes_for_prefix(prefix).unwrap(),
        vec![buffered],
        "a deleted index must remain deletable without a live tenant directory"
    );
}
