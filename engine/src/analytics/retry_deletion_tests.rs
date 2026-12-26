use super::*;
use serde_json::json;

const PREFIX: &str = "0123456789abcdef0123456789abcde0_";
const OTHER: &str = "0123456789abcdef0123456789abcde1_products";

fn event(index: &str, token: &str, object: &str, receipt: i64) -> InsightEvent {
    let mut event: InsightEvent = serde_json::from_value(json!({
        "eventType":"view", "eventName":"Viewed", "index":index,
        "userToken":token, "objectIDs":[object], "timestamp":receipt
    }))
    .unwrap();
    event.received_at_ms = Some(receipt);
    event
}

#[tokio::test]
async fn check_and_apply_cover_failed_batches_without_republishing_deleted_events() {
    let root = tempfile::TempDir::new().unwrap();
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 100_000,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(config.clone());
    let live = format!("{PREFIX}products");
    let retired = format!("{PREFIX}retired");
    let tenants = root.path().join("tenants");
    for index in [live.as_str(), retired.as_str(), OTHER] {
        std::fs::create_dir_all(tenants.join(index)).unwrap();
    }
    collector.bind_index_data_dir(tenants.clone());
    let cutoff = chrono::Utc::now().timestamp_millis();
    let mut authenticated = event(&live, "anonymous", "old-authenticated", cutoff);
    authenticated.authenticated_user_token = Some("target".to_owned());
    let kept = [
        event(&live, "target", "new-retry", cutoff + 1),
        event(&live, "neighbor", "neighbor-retry", cutoff),
        event(OTHER, "target", "other-customer", cutoff),
        event(&live, "target", "new-buffer", cutoff + 1),
    ];
    collector
        .try_record_insights(vec![
            event(&live, "target", "old-retry", cutoff),
            authenticated,
            event(&retired, "target", "retired-retry", cutoff),
            kept[0].clone(),
            kept[1].clone(),
            kept[2].clone(),
        ])
        .unwrap();
    collector.set_insight_write_hook_for_test(Some(Arc::new(|_| {
        Err("injected full disk before publication".to_owned())
    })));
    collector.flush_insights();
    assert_eq!(collector.insight_retries.lock().unwrap().len(), 3);
    assert!(collector.insight_buffer.lock().unwrap().is_empty());
    assert_eq!(collector.pending_insight_events(), 6);
    std::fs::remove_dir(tenants.join(&retired)).unwrap();
    collector
        .try_record_insights(vec![
            event(&live, "target", "old-buffer", cutoff),
            kept[3].clone(),
        ])
        .unwrap();
    assert_eq!(
        collector.event_indexes_for_prefix(PREFIX).unwrap(),
        vec![live.clone(), retired.clone()],
        "Check must discover failed batches, including a deleted tenant"
    );
    assert_eq!(
        collector.event_indexes_for_prefix(&OTHER[..33]).unwrap(),
        vec![OTHER.to_owned()],
        "retry discovery crossed the last customer-prefix digit"
    );
    assert_eq!(
        collector
            .purge_user_token_before_where_index("target", cutoff, &|index| {
                index.starts_with(PREFIX)
            })
            .unwrap(),
        4,
        "Apply must remove eligible primary/authenticated retry and buffered rows"
    );
    assert_eq!(collector.pending_insight_events(), kept.len());
    let kept_bytes: usize = kept.iter().map(buffered_weight).sum();
    assert_eq!(
        collector.insight_bytes.load(Ordering::Relaxed),
        kept_bytes,
        "Apply must release exactly the deleted events' byte charges"
    );
    {
        let retries = collector.insight_retries.lock().unwrap();
        assert_eq!(retries.len(), 2, "empty failed batch must be removed");
        for batch in retries.iter() {
            assert_eq!(
                batch.bytes,
                batch.events.iter().map(buffered_weight).sum::<usize>(),
                "partial retry deletion left its old byte charge"
            );
        }
    }
    assert_eq!(
        collector.event_indexes_for_prefix(PREFIX).unwrap(),
        vec![live.clone()],
        "Check still reports the emptied failed batch"
    );
    collector.set_insight_write_hook_for_test(None);
    collector.flush_insights();
    assert_eq!(collector.pending_insight_events(), 0);
    assert_eq!(collector.insight_bytes.load(Ordering::Relaxed), 0);
    assert!(collector.insight_retries.lock().unwrap().is_empty());
    let query = crate::analytics::AnalyticsQueryEngine::new(config);
    let rows = query
        .query_events(&live, "SELECT object_ids FROM events ORDER BY object_ids")
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["object_ids"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("[\"neighbor-retry\"]"),
            json!("[\"new-buffer\"]"),
            json!("[\"new-retry\"]")
        ],
        "successful retry republished deleted events or lost retained events"
    );
    assert!(query
        .query_events(&retired, "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        query
            .query_events(OTHER, "SELECT * FROM events")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn reserved_receipt_is_stamped_before_charging_and_keeps_its_byte_budget() {
    let root = tempfile::TempDir::new().unwrap();
    let collector = AnalyticsCollector::new(AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 100_000,
        retention_days: 90,
    });
    let mut unstamped = event("docs", "target", "reserved", 1);
    unstamped.received_at_ms = None;
    let reservation = collector.reserve_insights(vec![unstamped]).unwrap();
    let receipt = reservation.events[0]
        .received_at_ms
        .expect("reservation must stamp receipt before charging bytes");
    assert_eq!(
        collector.insight_bytes.load(Ordering::Relaxed),
        buffered_weight(&reservation.events[0])
    );
    let events = reservation.record().unwrap();
    assert_eq!(events[0].received_at_ms, Some(receipt));
    collector
        .purge_user_token_before_where_index("target", receipt, &|_| true)
        .unwrap();
    assert_eq!(collector.pending_insight_events(), 0);
    assert_eq!(
        collector.insight_bytes.load(Ordering::Relaxed),
        0,
        "receipt stamping changed the reserved byte charge"
    );
}
