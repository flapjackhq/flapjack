//! Events for an index this server does not hold are answered 200 and not kept.
use super::*;

#[path = "insights_moved_index_tests.rs"]
mod moved_index;

/// One server: an index folder root and its analytics, reopened by `restart`.
struct Node {
    tmp: TempDir,
    manager: Arc<flapjack::IndexManager>,
    collector: Arc<AnalyticsCollector>,
    app: Router,
}

impl Node {
    fn new(indexes: &[&str]) -> Self {
        let node = Self::open(TempDir::new().unwrap());
        for index in indexes {
            node.manager.create_tenant(index).unwrap();
        }
        node
    }

    fn open(tmp: TempDir) -> Self {
        let manager = flapjack::IndexManager::new(tmp.path());
        let collector = AnalyticsCollector::new(test_analytics_config(&tmp));
        manager.set_analytics_collector(Arc::clone(&collector));
        let app = app_router(Arc::clone(&collector)).layer(Extension(Arc::new(
            IdempotencyCache::new(std::time::Duration::from_secs(60)),
        )));
        Self {
            tmp,
            manager,
            collector,
            app,
        }
    }

    fn restart(self) -> Self {
        let Self { tmp, manager, .. } = self;
        drop(manager);
        Self::open(tmp)
    }

    async fn post(&self, events: &[serde_json::Value]) -> Response {
        send_json_request(
            &self.app,
            Method::POST,
            "/1/events",
            json!({ "events": events }),
        )
        .await
    }

    async fn accept(&self, events: &[serde_json::Value]) {
        let response = self.post(events).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await,
            json!({"status": 200, "message": "OK"})
        );
    }

    async fn stored(&self, index: &str) -> Vec<String> {
        self.collector.flush_all();
        AnalyticsQueryEngine::new(self.collector.config().clone())
            .query_events(index, "SELECT event_name FROM events ORDER BY event_name")
            .await
            .unwrap()
            .iter()
            .map(|row| row["event_name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn analytics_exist(&self, index: &str) -> bool {
        self.collector
            .config()
            .target_artifact_paths(index)
            .index_root
            .exists()
    }

    fn dropped(&self) -> u64 {
        self.collector
            .analytics_metrics_snapshot()
            .dropped_events_total
    }

    /// The complete event and byte budget can be taken again.
    fn assert_all_room_returned(&self) {
        assert_eq!(self.collector.pending_insight_events(), 0, "count leaked");
        let event = |object: String| serde_json::from_value(event("docs", "room", &object));
        drop(
            self.collector
                .reserve_insights(vec![event("sku".into()).unwrap(); 20_000])
                .expect("dropped events kept event room"),
        );
        drop(
            self.collector
                .reserve_insights(vec![event("x".repeat(MIB * 31 + MIB / 2)).unwrap()])
                .expect("dropped events kept byte room"),
        );
    }
}

const MIB: usize = 1024 * 1024;

fn event(index: &str, name: &str, object: &str) -> serde_json::Value {
    json!({"eventType": "view", "eventName": name, "index": index,
        "userToken": "customer-1", "objectIDs": [object]})
}

#[tokio::test]
async fn never_existing_index_is_accepted_counted_and_not_kept() {
    let node = Node::new(&["docs"]);
    node.accept(&[event("nowhere", "lost", "sku")]).await;
    assert_eq!(node.dropped(), 1);
    assert!(node.stored("nowhere").await.is_empty());
    assert!(!node.analytics_exist("nowhere"));
    let debug = send_empty_request(&node.app, Method::GET, "/1/events/debug").await;
    assert_eq!(body_json(debug).await["count"], 0);
}

#[tokio::test]
async fn index_created_afterwards_starts_without_the_earlier_events() {
    let node = Node::new(&[]);
    node.accept(&[event("later", "before", "sku")]).await;
    node.manager.create_tenant("later").unwrap();
    node.accept(&[event("later", "after", "sku")]).await;
    assert_eq!(node.stored("later").await, ["after"]);
    assert_eq!(node.dropped(), 1);
}

#[tokio::test]
async fn late_events_do_not_undo_a_finished_deletion_even_after_restart() {
    let node = Node::new(&["docs"]);
    node.accept(&[event("docs", "old", "sku")]).await;
    assert_eq!(node.stored("docs").await, ["old"]);
    node.manager
        .delete_tenant(&"docs".to_string())
        .await
        .unwrap();

    node.accept(&[event("docs", "late", "sku")]).await;
    assert!(node.stored("docs").await.is_empty());
    assert!(!node.analytics_exist("docs"));

    let node = node.restart();
    node.accept(&[event("docs", "late after restart", "sku")])
        .await;
    assert!(node.stored("docs").await.is_empty());
    assert!(!node.analytics_exist("docs"));

    node.manager.create_tenant("docs").unwrap();
    node.accept(&[event("docs", "new", "sku")]).await;
    assert_eq!(node.stored("docs").await, ["new"]);
}

#[tokio::test]
async fn running_deletion_drops_its_events_and_keeps_other_indexes() {
    let node = Node::new(&["docs", "other"]);
    node.accept(&[event("docs", "old", "sku")]).await;
    assert_eq!(node.stored("docs").await, ["old"]);
    let quarantine = node.collector.config().data_dir.join(".docs-delete-test");
    node.collector
        .stage_index_deletion("docs", &quarantine)
        .unwrap();
    node.accept(&[
        event("docs", "during", "sku"),
        event("other", "kept", "sku"),
    ])
    .await;
    assert_eq!(node.stored("other").await, ["kept"]);
    assert!(!node.analytics_exist("docs"));
    assert_eq!(node.dropped(), 1);

    // A deletion that is taken back returns the stored events and reopens the index.
    node.collector
        .rollback_index_deletion("docs", &quarantine)
        .unwrap();
    node.accept(&[event("docs", "reopened", "sku")]).await;
    assert_eq!(node.stored("docs").await, ["old", "reopened"]);
    node.assert_all_room_returned();
}

#[tokio::test]
async fn mixed_batch_keeps_every_event_of_the_existing_indexes() {
    let node = Node::new(&["docs", "other"]);
    node.accept(&[
        event("nowhere", "lost first", "sku"),
        event("docs", "a", "sku"),
        event("elsewhere", "lost", "sku"),
        event("other", "b", "sku"),
        event("docs", "c", "sku"),
        event("nowhere", "lost last", "sku"),
    ])
    .await;
    assert_eq!(node.collector.pending_insight_events(), 3);
    assert_eq!(node.stored("docs").await, ["a", "c"]);
    assert_eq!(node.stored("other").await, ["b"]);
    assert!(!node.analytics_exist("nowhere") && !node.analytics_exist("elsewhere"));
    let metrics = node.collector.analytics_metrics_snapshot();
    assert_eq!(
        (metrics.accepted_events_total, metrics.dropped_events_total),
        (6, 3)
    );
    node.assert_all_room_returned();
}

#[tokio::test]
async fn replayed_mixed_batch_neither_repeats_nor_revives_events() {
    let node = Node::new(&["docs"]);
    let events = [event("docs", "kept", "sku"), event("later", "lost", "sku")];
    let post = || {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/1/events")
            .header("content-type", "application/json")
            .header("x-algolia-application-id", "app-1")
            .header(IDEMPOTENCY_HEADER, "mixed-1")
            .body(Body::from(json!({ "events": events }).to_string()))
            .unwrap();
        node.app.clone().oneshot(request)
    };
    let first = post().await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    node.manager.create_tenant("later").unwrap();
    let replay = post().await.unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(
        replay.headers()["x-flapjack-idempotency-replayed"],
        "true",
        "the retry was recorded as a new request"
    );
    assert_eq!(body_json(first).await, body_json(replay).await);
    assert_eq!(node.stored("docs").await, ["kept"]);
    assert!(node.stored("later").await.is_empty());
    assert_eq!(node.dropped(), 1);
    node.assert_all_room_returned();
}

#[tokio::test]
async fn index_held_only_by_the_other_machine_is_not_kept_here() {
    let holder = Node::new(&["docs"]);
    let other = Node::new(&[]);
    let batch = [event("docs", "seen", "sku")];
    other.accept(&batch).await;
    holder.accept(&batch).await;
    assert_eq!(holder.stored("docs").await, ["seen"]);
    assert!(other.stored("docs").await.is_empty());
    assert_eq!((holder.dropped(), other.dropped()), (0, 1));
}

#[tokio::test]
async fn repeated_dropped_events_return_their_event_and_byte_room() {
    let node = Node::new(&["docs"]);
    // 25,000 events pass the 20,000-event budget.
    for _ in 0..25 {
        node.accept(&vec![event("nowhere", "lost", "sku"); 1000])
            .await;
    }
    // 40 MiB pass the 32 MiB budget, alone and beside a kept event.
    let large = "x".repeat(MIB);
    for n in 0..40 {
        let lost = event("nowhere", "lost", &large);
        if n % 2 == 0 {
            node.accept(&[lost]).await;
        } else {
            node.accept(&[event("docs", "kept", "sku"), lost]).await;
        }
    }
    assert_eq!(node.collector.pending_insight_events(), 20);
    assert_eq!(node.stored("docs").await.len(), 20);
    assert_eq!(node.dropped(), 25_040);
    node.assert_all_room_returned();
}

#[tokio::test]
async fn full_room_still_answers_429_and_records_nothing_of_the_batch() {
    let node = Node::new(&["docs"]);
    for _ in 0..20 {
        node.accept(&vec![event("docs", "accepted", "sku"); 1000])
            .await;
    }
    let batch = [
        event("docs", "refused", "sku"),
        event("nowhere", "lost", "sku"),
    ];
    let refused = node.post(&batch).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()["retry-after"], "1");
    assert_eq!(node.dropped(), 0);
    let stored = node.stored("docs").await;
    assert_eq!(stored.len(), 20_000);
    assert!(stored.iter().all(|name| name == "accepted"));
    node.accept(&batch).await;
    assert_eq!(node.stored("docs").await.len(), 20_001);
}
