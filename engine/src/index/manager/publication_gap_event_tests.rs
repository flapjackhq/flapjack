//! Copying or moving onto a live index leaves its folder absent between two
//! renames. Events and searches recorded or flushed exactly there belong to an
//! index that exists: each is stored once.
use super::*;
use crate::analytics::schema::{InsightEvent, SearchEvent};
use crate::analytics::{AnalyticsCollector, AnalyticsConfig, AnalyticsQueryEngine};
use crate::index::manager::publication::{
    set_publication_hook_for_test, PublicationFaultHook, PublicationFaultPoint,
    PublicationOperation,
};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;

const SOURCE: &str = "event_source";
const LIVE: &str = "event_live";

fn collector(root: &TempDir, manager: &IndexManager) -> Arc<AnalyticsCollector> {
    let collector = AnalyticsCollector::new(AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    });
    manager.set_analytics_collector(Arc::clone(&collector));
    collector
}

fn insight(name: &str) -> InsightEvent {
    serde_json::from_value(serde_json::json!({"eventType": "view", "eventName": name,
        "index": LIVE, "userToken": "customer-1", "objectIDs": ["sku"]}))
    .unwrap()
}

fn search(query: &str) -> SearchEvent {
    SearchEvent {
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        query: query.to_string(),
        query_id: None,
        index_name: LIVE.to_string(),
        nb_hits: 1,
        processing_time_ms: 1,
        user_token: None,
        user_ip: None,
        filters: None,
        facets: None,
        analytics_tags: None,
        page: 0,
        hits_per_page: 20,
        has_results: true,
        country: None,
        region: None,
        experiment_id: None,
        variant_id: None,
        assignment_method: None,
    }
}

/// Records and flushes on its own thread, as a request would, while the
/// publication is held between its renames.
struct RecordInGap {
    collector: Arc<AnalyticsCollector>,
    live: PathBuf,
    /// A move onto the index replaces its stored analytics after the gap, so
    /// only a copy can flush there and keep the result.
    flush: bool,
    gaps: AtomicUsize,
}

impl PublicationFaultHook for RecordInGap {
    fn before_operation(&self, operation: &PublicationOperation) -> Result<()> {
        if !matches!(
            operation,
            PublicationOperation::Checkpoint(PublicationFaultPoint::AfterTargetBackup)
        ) {
            return Ok(());
        }
        assert!(!self.live.exists(), "the live folder must be absent");
        let (done_tx, done_rx) = mpsc::channel();
        let (collector, flush) = (Arc::clone(&self.collector), self.flush);
        std::thread::spawn(move || {
            collector
                .reserve_insights(vec![insight("gap")])
                .unwrap()
                .record()
                .unwrap();
            collector.record_search(search("gap"));
            if flush {
                collector.flush_all();
            }
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("recording must not wait for the renames");
        self.gaps.fetch_add(1, AtomicOrdering::SeqCst);
        Ok(())
    }
}

async fn stored(collector: &AnalyticsCollector) -> (Vec<String>, Vec<String>) {
    collector.flush_all();
    let engine = AnalyticsQueryEngine::new(collector.config().clone());
    let names = |rows: Vec<serde_json::Value>, column: &str| {
        rows.iter()
            .map(|row| row[column].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    (
        names(
            engine
                .query_events(LIVE, "SELECT event_name FROM events ORDER BY event_name")
                .await
                .unwrap(),
            "event_name",
        ),
        names(
            engine
                .query_searches(LIVE, "SELECT query FROM searches ORDER BY query")
                .await
                .unwrap(),
            "query",
        ),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_and_move_onto_a_live_index_store_what_was_recorded_in_the_gap() {
    for (operation, expected) in [("copy", vec!["before", "gap"]), ("move", vec!["gap"])] {
        let root = TempDir::new().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let manager = IndexManager::new(&data);
        let collector = collector(&root, &manager);
        manager.create_tenant(SOURCE).unwrap();
        manager.create_tenant(LIVE).unwrap();
        // Recorded and stored before; a copy keeps it, a move replaces it.
        collector.record_insight(insight("before"));
        collector.record_search(search("before"));
        collector.flush_all();
        let hook = Arc::new(RecordInGap {
            collector: Arc::clone(&collector),
            live: data.join(LIVE),
            flush: operation == "copy",
            gaps: AtomicUsize::new(0),
        });
        let _hook = set_publication_hook_for_test(&data, hook.clone());
        if operation == "copy" {
            manager.copy_index(SOURCE, LIVE, None).await.unwrap();
        } else {
            manager.move_index(SOURCE, LIVE).await.unwrap();
        }
        assert_eq!(hook.gaps.load(AtomicOrdering::SeqCst), 1, "{operation}");
        let (events, searches) = stored(&collector).await;
        assert_eq!(events, expected, "{operation}: events");
        assert_eq!(searches, expected, "{operation}: searches");
        assert_eq!(collector.pending_insight_events(), 0);
        let dropped = collector.analytics_metrics_snapshot().dropped_events_total;
        assert_eq!(dropped, 0, "{operation}");
    }
}

/// A creator holds the index's load lock and then wants the event lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_recorded_while_the_creator_holds_the_load_lock_does_not_deadlock() {
    let root = TempDir::new().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let manager = IndexManager::new(&data);
    let collector = collector(&root, &manager);
    let (seen_tx, seen_rx) = mpsc::channel();
    let _hook = {
        let collector = Arc::clone(&collector);
        manager.set_configuration_load_hook_for_test(Arc::new(move |name, kind| {
            if name == LIVE && kind == "new-tree" {
                let (collector, seen) = (Arc::clone(&collector), seen_tx.clone());
                let (done_tx, done_rx) = mpsc::channel();
                std::thread::spawn(move || {
                    collector.record_insight(insight("during"));
                    let _ = done_tx.send(());
                });
                // Reported, not asserted: a panic here would poison the lock.
                let finished = done_rx.recv_timeout(Duration::from_secs(5)).is_ok();
                let _ = seen.send(finished);
            }
        }))
    };
    let creating = {
        let manager = Arc::clone(&manager);
        tokio::task::spawn_blocking(move || manager.create_tenant(LIVE))
    };
    tokio::time::timeout(Duration::from_secs(20), creating)
        .await
        .expect("creation waits for the event")
        .unwrap()
        .unwrap();
    assert!(seen_rx.recv().unwrap(), "the event waited for the creator");
    assert_eq!(stored(&collector).await.0, ["during"]);
}
