mod durability {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn config(tmp: &tempfile::TempDir, flush_size: usize) -> AnalyticsConfig {
        AnalyticsConfig {
            enabled: true,
            data_dir: tmp.path().join("analytics"),
            flush_interval_secs: 60,
            flush_size,
            retention_days: 90,
        }
    }

    fn view(name: &str, timestamp: i64) -> InsightEvent {
        serde_json::from_value(serde_json::json!({
            "eventType": "view", "eventName": name, "index": "docs",
            "userToken": "customer-1", "objectIDs": ["a"], "timestamp": timestamp
        }))
        .unwrap()
    }

    fn event_rows(config: &AnalyticsConfig) -> Vec<serde_json::Value> {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                crate::analytics::AnalyticsQueryEngine::new(config.clone()).query_events(
                    "docs",
                    "SELECT event_name, timestamp_ms FROM events ORDER BY timestamp_ms",
                ),
            )
            .unwrap()
    }

    #[test]
    fn full_disk_keeps_accepted_events_for_the_next_flush() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 2);
        let collector = AnalyticsCollector::new(config.clone());
        let full = Arc::new(AtomicBool::new(true));
        let disk = Arc::clone(&full);
        collector.set_insight_write_hook_for_test(Some(Arc::new(move |after_publish| {
            if !after_publish && disk.load(Ordering::SeqCst) {
                Err(std::io::Error::from_raw_os_error(28).to_string())
            } else {
                Ok(())
            }
        })));
        let now = chrono::Utc::now().timestamp_millis();
        collector.record_insight(view("first", now));
        collector.record_insight(view("second", now + 1));
        collector.flush_insights();
        assert_eq!(
            collector.pending_insight_events(),
            2,
            "failed publication lost its retained batch"
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            2
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().dropped_events_total,
            0,
            "accepted events were discarded after the full-disk failure"
        );
        assert!(event_rows(&config).is_empty());
        full.store(false, Ordering::SeqCst);
        collector.flush_all();
        let rows = event_rows(&config);
        assert_eq!(
            rows.len(),
            2,
            "the next flush must persist both accepted events"
        );
        assert_eq!(rows[0]["event_name"], "first");
        assert_eq!(rows[1]["event_name"], "second");
        collector.flush_all();
        assert_eq!(
            event_rows(&config).len(),
            2,
            "a completed retry must not repeat its batch"
        );
    }

    #[test]
    fn retained_batch_recreates_its_missing_partition() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 100_000);
        let collector = AnalyticsCollector::new(config.clone());
        let mut retained = view("retained", 1);
        retained.index = "other".into();
        collector.try_record_insights(vec![retained]).unwrap();
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| Err("full disk".into()))));
        collector.flush_insights();
        std::fs::remove_dir_all(config.events_dir("other")).unwrap();
        collector.clear_index("docs").unwrap();
        collector.set_insight_write_hook_for_test(None);
        collector.flush_insights();
        assert_eq!(
            collector.pending_insight_events(),
            0,
            "missing partition stranded a retained batch"
        );
        let rows = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                crate::analytics::AnalyticsQueryEngine::new(config)
                    .query_events("other", "SELECT event_name FROM events"),
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn reserved_byte_budget_refills_after_cancel_flush_and_purge() {
        let tmp = tempfile::TempDir::new().unwrap();
        let collector = AnalyticsCollector::new(config(&tmp, 100_000));
        let mut event = view("large", 1);
        event.object_ids = vec!["x".repeat(1024 * 1024)];
        let batch = || vec![event.clone(); 30];
        let pending = collector.reserve_insights(batch()).unwrap();
        assert!(
            collector.reserve_insights(vec![event.clone(); 3]).is_err(),
            "reserved ingestion bypassed its byte budget"
        );
        drop(pending);
        collector
            .reserve_insights(batch())
            .expect("cancellation did not return the byte budget")
            .record()
            .unwrap();
        collector.flush_insights();
        collector
            .reserve_insights(batch())
            .expect("flush did not return the byte budget")
            .record()
            .unwrap();
        collector.purge_user_token("customer-1").unwrap();
        let _refill = collector
            .reserve_insights(batch())
            .expect("purge did not return the byte budget");
    }

    #[test]
    fn overlapping_search_recorders_keep_both_rows() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 100_000);
        let collector = AnalyticsCollector::new(config.clone());
        let (locked, held) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        *collector.search_record_after_lock_hook.lock().unwrap() = Some(Arc::new(move || {
            if let Some(wait) = wait.lock().unwrap().take() {
                locked.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }));
        let first = Arc::clone(&collector);
        let owner = std::thread::spawn(move || first.record_search(search_event("docs", "first")));
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        let (started, entered) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let other = Arc::clone(&collector);
        let recorder = std::thread::spawn(move || {
            started.send(()).unwrap();
            other.record_search(search_event("docs", "second"));
            done.send(()).unwrap();
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let returned_while_locked = finished.recv_timeout(Duration::from_millis(100)).is_ok();
        release.send(()).unwrap();
        owner.join().unwrap();
        recorder.join().unwrap();
        assert!(
            !returned_while_locked,
            "contended search returned without enqueueing"
        );
        collector.flush_searches();
        let rows = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                crate::analytics::AnalyticsQueryEngine::new(config)
                    .query_searches("docs", "SELECT query_id FROM searches ORDER BY query_id"),
            )
            .unwrap();
        assert_eq!(rows.len(), 2, "ordinary contention lost a search row");
        assert!(collector.lookup_query_id("second").is_some());
    }

    #[test]
    fn retry_after_publication_failure_does_not_duplicate_the_batch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 2);
        let collector = AnalyticsCollector::new(config.clone());
        let fail = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writes = Arc::clone(&attempts);
        collector.set_insight_write_hook_for_test(Some(Arc::new(move |after_publish| {
            if after_publish {
                writes.fetch_add(1, Ordering::SeqCst);
            }
            if after_publish && fail.swap(false, Ordering::SeqCst) {
                Err("injected directory sync failure after publication".to_owned())
            } else {
                Ok(())
            }
        })));
        let now = chrono::Utc::now().timestamp_millis();
        collector.record_insight(view("first", now));
        collector.record_insight(view("second", now + 1));
        collector.flush_insights();
        assert_eq!(event_rows(&config).len(), 2);
        collector.flush_all();
        let rows = event_rows(&config);
        assert_eq!(
            rows.len(),
            2,
            "retry published a second copy of the accepted batch"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "failed directory sync was not retried"
        );
        assert_eq!(rows[0]["timestamp_ms"], now);
        assert_eq!(rows[1]["timestamp_ms"], now + 1);
        assert_eq!(
            collector.analytics_metrics_snapshot().dropped_events_total,
            0
        );
    }

    #[test]
    fn publication_panic_keeps_batch_and_capacity_for_retry() {
        for panic_after_publish in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let config = config(&tmp, 100_000);
            let collector = AnalyticsCollector::new(config.clone());
            collector
                .try_record_insights(vec![view("accepted", 1)])
                .unwrap();
            collector.set_insight_write_hook_for_test(Some(Arc::new(move |after| {
                assert_ne!(after, panic_after_publish, "injected publication panic");
                Ok(())
            })));
            collector.flush_insights();
            assert_eq!(
                collector.pending_insight_events(),
                1,
                "panic lost pending capacity"
            );
            collector.set_insight_write_hook_for_test(None);
            collector.flush_insights();
            assert_eq!(
                collector.pending_insight_events(),
                0,
                "panic stranded pending capacity"
            );
            assert_eq!(
                event_rows(&config).len(),
                1,
                "panic lost or duplicated the accepted batch"
            );
        }
    }

    #[test]
    fn pending_event_bound_rejects_the_whole_next_batch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 100_000);
        let collector = AnalyticsCollector::new(config.clone());
        let now = chrono::Utc::now().timestamp_millis();
        collector
            .try_record_insights(vec![view("accepted", now); 20_000])
            .unwrap();
        let rejected = collector.try_record_insights(vec![view("rejected", now + 1); 2]);
        assert!(
            rejected.is_err(),
            "a full pending-event queue still accepted another batch"
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            20_000,
            "capacity rejection must not accept a prefix of the request"
        );
        collector.flush_all();
        let rows = event_rows(&config);
        assert_eq!(rows.len(), 20_000);
        assert!(rows.iter().all(|row| row["event_name"] == "accepted"));
    }

    #[test]
    fn queued_capacity_returns_on_cancellation_rejection_and_disabled_recording() {
        let tmp = tempfile::TempDir::new().unwrap();
        let collector = AnalyticsCollector::new(config(&tmp, 100_000));
        let queued = collector
            .reserve_insights(vec![view("queued", 1); 20_000])
            .unwrap();
        assert!(
            collector.reserve_insights(vec![view("excess", 1)]).is_err(),
            "queued requests escaped the pending budget"
        );
        drop(queued);
        assert_eq!(
            collector.pending_insight_events(),
            0,
            "cancelled queue entry leaked capacity"
        );
        let closed = collector
            .reserve_insights(vec![view("deleted", 1)])
            .unwrap();
        collector
            .search_mutation
            .lock()
            .unwrap()
            .deleted
            .insert("docs".into());
        assert!(
            closed.record().is_ok(),
            "a closed index refused the request"
        );
        assert!(collector.insight_buffer.lock().unwrap().is_empty());
        assert_eq!(
            (
                collector.pending_insight_events(),
                collector.insight_bytes.load(Ordering::Relaxed),
            ),
            (0, 0),
            "dropped queue entry leaked capacity"
        );
        let mut disabled = config(&tmp, 100_000);
        disabled.enabled = false;
        let disabled = AnalyticsCollector::new(disabled);
        disabled
            .reserve_insights(vec![view("disabled", 1)])
            .unwrap()
            .record()
            .unwrap();
        disabled
            .reserve_insights(Vec::new())
            .unwrap()
            .record()
            .unwrap();
        assert_eq!(
            disabled.pending_insight_events(),
            0,
            "disabled or empty ingestion leaked capacity"
        );
    }

    #[test]
    fn search_admission_crosses_threshold_without_waiting_for_event_disk_work() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 1);
        let collector = AnalyticsCollector::new(config.clone());
        let (entered, held) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        collector.set_insight_write_hook_for_test(Some(Arc::new(move |after_publish| {
            if !after_publish {
                if let Some(wait) = wait.lock().unwrap().take() {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5))
                        .map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        })));
        let writer = Arc::clone(&collector);
        let write = std::thread::spawn(move || {
            writer.record_insight(view("held flush", chrono::Utc::now().timestamp_millis()));
            writer.flush_insights();
        });
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        let (done, finished) = mpsc::channel();
        let search = Arc::clone(&collector);
        let request = std::thread::spawn(move || {
            search.record_search(search_event("docs", "first-search"));
            search.record_search(search_event("docs", "second-search"));
            done.send(()).unwrap();
        });
        let prompt = finished.recv_timeout(Duration::from_millis(200)).is_ok();
        release.send(()).unwrap();
        write.join().unwrap();
        request.join().unwrap();
        assert!(
            prompt,
            "search admission waited for an event's analytics disk work"
        );
        assert_eq!(
            collector.search_mutation.lock().unwrap().events.len(),
            2,
            "prompt search responses must enqueue both analytics events"
        );
        for _ in 2..20_000 {
            collector.record_search(search_event("docs", "queued-search"));
        }
        collector.record_search(search_event("docs", "excess-search"));
        assert_eq!(
            collector.search_mutation.lock().unwrap().events.len(),
            20_000,
            "search queue exceeded its event bound"
        );
        collector.flush_all();
        let rows = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                crate::analytics::AnalyticsQueryEngine::new(config.clone())
                    .query_searches("docs", "SELECT COUNT(*) AS count FROM searches"),
            )
            .unwrap();
        assert_eq!(rows[0]["count"], serde_json::json!(20_000));
        let mut oversized = search_event("docs", "oversized-search");
        oversized.query = "x".repeat(33 * 1024 * 1024);
        collector.record_search(oversized);
        assert!(
            collector.search_mutation.lock().unwrap().events.is_empty(),
            "oversized search analytics was admitted"
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().dropped_events_total,
            2
        );
    }
    #[test]
    fn failed_batch_cannot_return_after_index_deletion_and_recreation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 100_000);
        let collector = AnalyticsCollector::new(config.clone());
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| Err("full disk".into()))));
        let (entered, held) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        *collector.insight_retry_after_failure_hook.lock().unwrap() = Some(Arc::new(move || {
            if let Some(wait) = wait.lock().unwrap().take() {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }));
        collector.record_insight(view(
            "deleted generation",
            chrono::Utc::now().timestamp_millis(),
        ));
        let writer = Arc::clone(&collector);
        let flush = std::thread::spawn(move || writer.flush_insights());
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        let quarantine = config.index_deletion_quarantine_path("docs");
        collector.stage_index_deletion("docs", &quarantine).unwrap();
        collector
            .finish_index_deletion("docs", &quarantine)
            .unwrap();
        collector.activate_index("docs");
        release.send(()).unwrap();
        flush.join().unwrap();
        collector.set_insight_write_hook_for_test(None);
        collector.record_insight(view(
            "new generation",
            chrono::Utc::now().timestamp_millis(),
        ));
        collector.flush_all();
        collector.flush_all();
        let rows = event_rows(&config);
        assert_eq!(
            rows.len(),
            1,
            "retry restored a deleted generation's events"
        );
        assert_eq!(rows[0]["event_name"], "new generation");
        assert_eq!(collector.pending_insight_events(), 0);
    }

    #[test]
    fn failed_batch_user_purge_preserves_only_other_users() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 1);
        let collector = AnalyticsCollector::new(config.clone());
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| Err("full disk".into()))));
        let now = chrono::Utc::now().timestamp_millis();
        let mut other = view("retained", now + 1);
        other.user_token = "customer-2".into();
        collector
            .try_record_insights(vec![view("deleted", now), other])
            .unwrap();
        collector.flush_insights();
        collector.purge_user_token("customer-1").unwrap();
        collector.set_insight_write_hook_for_test(None);
        collector.flush_all();
        let rows = event_rows(&config);
        assert_eq!(
            rows.len(),
            1,
            "retry restored a purged user or lost another user"
        );
        assert_eq!(rows[0]["event_name"], "retained");
        assert_eq!(collector.pending_insight_events(), 0);
    }
    #[test]
    fn pending_bytes_reject_a_large_batch_without_losing_accepted_events() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 100_000);
        let collector = AnalyticsCollector::new(config.clone());
        let now = chrono::Utc::now().timestamp_millis();
        collector
            .try_record_insights(vec![view("accepted", now)])
            .unwrap();
        let mut large = view("rejected", now + 1);
        large.object_ids = vec!["x".repeat(1024 * 1024)];
        let rejected = collector.try_record_insights(vec![large; 33]);
        assert!(
            rejected.is_err(),
            "pending event bytes exceeded their fixed bound"
        );
        collector.flush_all();
        let rows = event_rows(&config);
        assert_eq!(
            rows.len(),
            1,
            "byte rejection accepted a prefix or discarded an earlier success"
        );
        assert_eq!(rows[0]["event_name"], "accepted");
    }
    #[test]
    fn taken_search_batch_cannot_return_after_index_recreation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = config(&tmp, 100_000);
        let collector = AnalyticsCollector::new(config.clone());
        std::fs::create_dir_all(config.searches_dir("docs")).unwrap();
        collector.record_search(search_event("docs", "old-generation"));
        let (entered, held) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        *collector.search_flush_after_take_hook.lock().unwrap() = Some(Arc::new(move || {
            if let Some(wait) = wait.lock().unwrap().take() {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }));
        let writer = Arc::clone(&collector);
        let flush = std::thread::spawn(move || writer.flush_searches());
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        let quarantine = config.index_deletion_quarantine_path("docs");
        collector.stage_index_deletion("docs", &quarantine).unwrap();
        collector
            .finish_index_deletion("docs", &quarantine)
            .unwrap();
        collector.activate_index("docs");
        collector.record_search(search_event("docs", "new-generation"));
        release.send(()).unwrap();
        flush.join().unwrap();
        collector.flush_all();
        let rows = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                crate::analytics::AnalyticsQueryEngine::new(config)
                    .query_searches("docs", "SELECT query_id FROM searches"),
            )
            .unwrap();
        assert_eq!(
            rows,
            vec![serde_json::json!({"query_id":"new-generation"})],
            "a taken search batch restored deleted index data"
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().dropped_events_total,
            1
        );
        assert!(collector.lookup_query_id("old-generation").is_none());
    }
}
