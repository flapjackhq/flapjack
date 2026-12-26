mod durability {
    use super::*;
    use std::future::Future;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::task::Poll;
    use std::time::Duration;

    fn view(name: &str, timestamp: i64) -> serde_json::Value {
        json!({"eventType":"view", "eventName":name, "index":"docs",
            "userToken":"customer-1", "objectIDs":["a"], "timestamp":timestamp})
    }

    fn request(event: serde_json::Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/1/events")
            .header("content-type", "application/json")
            .header("x-algolia-application-id", "app-1")
            .body(Body::from(json!({"events":[event]}).to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn full_failed_receipt_table_rejects_before_recording_the_next_http_event() {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        let collector = AnalyticsCollector::new(config.clone());
        let path = tmp.path().join("receipts.db");
        let cache = Arc::new(
            crate::idempotency::IdempotencyCache::persistent(Duration::from_secs(300), &path)
                .unwrap(),
        );
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON idempotency_cache BEGIN SELECT RAISE(FAIL, 'disk full'); END;").unwrap();
        let app = app_router(Arc::clone(&collector)).layer(Extension(cache));
        let timestamp = chrono::Utc::now().timestamp_millis();
        for n in 0..1024 {
            let mut accepted = request(view("accepted", timestamp));
            accepted
                .headers_mut()
                .insert(IDEMPOTENCY_HEADER, format!("accepted-{n}").parse().unwrap());
            assert_eq!(
                app.clone().oneshot(accepted).await.unwrap().status(),
                StatusCode::OK
            );
        }
        let before = collector.analytics_metrics_snapshot();
        let mut rejected = request(view("refused", timestamp));
        rejected
            .headers_mut()
            .insert(IDEMPOTENCY_HEADER, "overflow".parse().unwrap());
        let response = app.oneshot(rejected).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "full receipt table accepted another key"
        );
        assert_eq!(response.headers()["retry-after"], "1");
        assert_eq!(
            collector.pending_insight_events(),
            1024,
            "receipt overflow recorded a rejected event"
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            before.accepted_events_total,
            "receipt overflow changed acceptance counters"
        );
        let debug = collector.get_debug_events(3000, None, None, None, None, None);
        assert_eq!(
            debug.len(),
            1024,
            "receipt overflow recorded a debugger effect"
        );
        assert!(debug.iter().all(|event| event.event_name == "accepted"));
        collector.flush_insights();
        let rows = AnalyticsQueryEngine::new(config)
            .query_events("docs", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1024, "receipt overflow changed published rows");
        assert!(rows.iter().all(|row| row["event_name"] == "accepted"));
    }

    #[tokio::test]
    async fn failed_receipt_write_replays_one_accepted_event_after_storage_recovers() {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        let collector = AnalyticsCollector::new(config.clone());
        let path = tmp.path().join("receipts.db");
        let cache = Arc::new(
            crate::idempotency::IdempotencyCache::persistent(Duration::from_secs(60), &path)
                .unwrap(),
        );
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON idempotency_cache BEGIN SELECT RAISE(FAIL, 'disk full'); END;").unwrap();
        let app = app_router(Arc::clone(&collector)).layer(Extension(cache));
        let keyed = || {
            let mut request = request(view("once", chrono::Utc::now().timestamp_millis()));
            request
                .headers_mut()
                .insert(IDEMPOTENCY_HEADER, "disk-retry".parse().unwrap());
            request
        };
        let first = app.clone().oneshot(keyed()).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| Err("full disk".into()))));
        collector.flush_insights();
        db.execute_batch("DROP TRIGGER fail_receipt;").unwrap();
        let retry = app.oneshot(keyed()).await.unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(
            retry
                .headers()
                .get("x-flapjack-idempotency-replayed")
                .and_then(|v| v.to_str().ok()),
            Some("true"),
            "failed receipt storage allowed duplicate ingestion"
        );
        collector.set_insight_write_hook_for_test(None);
        collector.flush_insights();
        let rows = AnalyticsQueryEngine::new(config)
            .query_events("docs", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "a retry counted the accepted event twice");
    }

    #[tokio::test]
    async fn stripe_waiters_leave_workers_free_for_events_and_periodic_flush() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_analytics_config(&tmp);
        config.flush_size = 1;
        let collector = AnalyticsCollector::new(config.clone());
        let cache = Arc::new(crate::idempotency::IdempotencyCache::new(
            Duration::from_secs(60),
        ));
        let app = app_router(Arc::clone(&collector)).layer(Extension(cache));
        let timestamp = chrono::Utc::now().timestamp_millis();
        let event: InsightEvent = serde_json::from_value(view("stripe", timestamp)).unwrap();
        let scope = event_idempotency_scope(&[event]);
        let stripe = event_idempotency_lock("app-1", &scope, "stripe-key")
            .lock()
            .await;
        let mut waiters = Vec::new();
        for _ in 0..4 {
            let mut request = request(view("stripe", timestamp));
            request
                .headers_mut()
                .insert(IDEMPOTENCY_HEADER, "stripe-key".parse().unwrap());
            let mut waiter = Box::pin(app.clone().oneshot(request));
            std::future::poll_fn(|cx| {
                assert!(
                    waiter.as_mut().poll(cx).is_pending(),
                    "stripe waiter was rejected instead of queued"
                );
                Poll::Ready(())
            })
            .await;
            waiters.push(waiter);
        }
        let flush_loop = tokio::spawn(Arc::clone(&collector).run_flush_loop());
        collector.wait_for_periodic_flush_start_for_test().await;
        let mut flushed = collector.subscribe_periodic_flush_completion_for_test();
        let response = app
            .oneshot(request(view("unrelated", timestamp + 1)))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "stripe waiters consumed all native workers"
        );
        tokio::time::timeout(Duration::from_secs(5), flushed.changed())
            .await
            .expect("periodic flush was starved by stripe waiters")
            .unwrap();
        assert_eq!(
            collector.pending_insight_events(),
            4,
            "periodic flush did not release the unrelated event"
        );
        drop(stripe);
        for waiter in waiters {
            assert_eq!(waiter.await.unwrap().status(), StatusCode::OK);
        }
        collector.shutdown();
        flush_loop.await.unwrap();
        let rows = AnalyticsQueryEngine::new(config)
            .query_events("docs", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            2,
            "queued retries must record once and flush alongside the unrelated event"
        );
    }

    #[tokio::test]
    async fn equal_events_with_distinct_timestamps_without_retry_id_both_count() {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        let collector = AnalyticsCollector::new(config.clone());
        let cache = Arc::new(crate::idempotency::IdempotencyCache::new(
            Duration::from_secs(60),
        ));
        let app = app_router(Arc::clone(&collector)).layer(Extension(cache));
        let now = chrono::Utc::now().timestamp_millis();
        for timestamp in [now, now + 1] {
            let response = app
                .clone()
                .oneshot(request(view("independent", timestamp)))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response
                .headers()
                .get("x-flapjack-idempotency-replayed")
                .is_none());
        }
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| Err("full disk".into()))));
        collector.flush_all();
        assert_eq!(
            collector.pending_insight_events(),
            2,
            "failed publication lost events answered 200"
        );
        collector.set_insight_write_hook_for_test(None);
        collector.flush_all();
        let rows = AnalyticsQueryEngine::new(config)
            .query_events(
                "docs",
                "SELECT timestamp_ms FROM events ORDER BY timestamp_ms",
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![json!({"timestamp_ms":now}), json!({"timestamp_ms":now + 1})],
            "independent calls without a retry id were incorrectly deduplicated"
        );
    }

    #[tokio::test]
    async fn full_disk_keeps_successes_and_rejects_the_next_whole_request() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_analytics_config(&tmp);
        config.flush_size = 1;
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
        let app = app_router(Arc::clone(&collector));
        let now = chrono::Utc::now().timestamp_millis();
        for batch in 0..20 {
            let response = send_json_request(
                &app,
                Method::POST,
                "/1/events",
                json!({"events":vec![view("accepted", now + batch); 1000]}),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            collector.flush_all();
        }
        let excess = send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events":[view("rejected", now + 30), view("rejected", now + 31)]}),
        )
        .await;
        let status = excess.status();
        let retry_after = excess.headers().get("retry-after").cloned();
        full.store(false, Ordering::SeqCst);
        collector.flush_all();
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "a full pending-event queue still returned success"
        );
        assert_eq!(retry_after.unwrap(), "1");
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            20_000
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().dropped_events_total,
            0,
            "full disk discarded events that already received 200"
        );
        let rows = AnalyticsQueryEngine::new(config)
            .query_events("docs", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(rows.len(), 20_000);
        assert!(rows.iter().all(|row| row["event_name"] == "accepted"));
    }

    #[test]
    fn cancelled_event_waves_queue_admitted_work_and_leave_the_search_pool_free() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_analytics_config(&tmp);
        config.flush_size = 1;
        let collector = AnalyticsCollector::new(config.clone());
        let fence = crate::pause_registry::GlobalMutationFence::open(tmp.path()).unwrap();
        std::fs::create_dir_all(config.events_dir("docs")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        // A GDPR disk mutation holds admission while its index writer waits on a reader.
        let reader = runtime
            .block_on(flapjack::analytics::hold_index_read_for_test(
                &config, "docs",
            ))
            .unwrap();
        let purge_collector = Arc::clone(&collector);
        let purge = std::thread::spawn(move || purge_collector.purge_user_token("blocking-user"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while flapjack::analytics::operation_counts_for_test(&config, "docs") != (1, 1, false) {
            assert!(
                std::time::Instant::now() < deadline,
                "purge did not reach the held disk admission"
            );
            std::thread::yield_now();
        }
        let (polled, observed) = mpsc::channel();
        let app = Router::new().route(
            "/1/events",
            post({
                let collector = Arc::clone(&collector);
                move |headers: HeaderMap, Json(body): Json<InsightsRequest>| {
                    let collector = Arc::clone(&collector);
                    let polled = polled.clone();
                    async move {
                        let observe = body.events[0].event_name.starts_with("held-");
                        let mut handler = Box::pin(post_events(
                            State(collector),
                            None,
                            None,
                            None,
                            None,
                            headers,
                            Json(body),
                        ));
                        if observe {
                            std::future::poll_fn(|cx| {
                                assert!(handler.as_mut().poll(cx).is_pending());
                                polled.send(()).unwrap();
                                Poll::Ready(())
                            })
                            .await;
                        }
                        handler.await
                    }
                }
            }),
        );
        let now = chrono::Utc::now().timestamp_millis();
        let mut callers = Vec::new();
        for n in 0..4 {
            let permit = fence.try_admit_mutation().unwrap();
            callers.push(
                runtime.spawn(crate::pause_registry::scope_request_mutation(
                    permit,
                    app.clone()
                        .oneshot(request(view(&format!("held-{n}"), now + n))),
                )),
            );
            observed.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        for caller in callers {
            caller.abort();
            assert!(runtime.block_on(caller).unwrap_err().is_cancelled());
        }
        let permit = fence.try_admit_mutation().unwrap();
        let mut excess = runtime.spawn(crate::pause_registry::scope_request_mutation(
            permit,
            app.clone().oneshot(request(view("excess", now + 10))),
        ));
        let queued = match runtime
            .block_on(async { tokio::time::timeout(Duration::from_millis(250), &mut excess).await })
        {
            Ok(result) => Some(result.unwrap().unwrap().status()),
            Err(_) => None,
        };
        let recommendation_collector = Arc::clone(&collector);
        let probe = runtime.spawn_blocking(move || {
            recommendation_collector.record_recommendation_request(
                "docs",
                "related-products",
                Some("550e8400-e29b-41d4-a716-446655440000"),
                None,
                None,
                chrono::Utc::now().timestamp_millis(),
            );
            "search worker available"
        });
        let search_available = runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(250), probe)
                .await
                .is_ok()
        });
        let mut native_done = collector.subscribe_native_completion_for_test();
        drop(reader);
        purge.join().unwrap().unwrap();
        let excess_status = if let Some(status) = queued {
            status
        } else {
            runtime
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), excess).await })
                .expect("admitted event never left the worker queue")
                .unwrap()
                .unwrap()
                .status()
        };
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while *native_done.borrow_and_update() < 4 {
                    native_done.changed().await.unwrap();
                }
            })
            .await
            .expect("detached native permits did not return");
            tokio::time::timeout(Duration::from_secs(5), fence.acquire("events-complete"))
                .await
                .unwrap()
                .unwrap();
            fence.release("events-complete").await.unwrap();
        });
        let recovered = runtime
            .block_on(app.oneshot(request(view("recovered", now + 20))))
            .unwrap();
        collector.flush_all();
        runtime.shutdown_timeout(Duration::from_secs(2));
        assert_eq!(
            queued, None,
            "worker occupancy rejected an event below the pending budget"
        );
        assert_eq!(excess_status, StatusCode::OK);
        assert!(
            search_available,
            "event recording occupied the search blocking pool"
        );
        assert_eq!(
            recovered.status(),
            StatusCode::OK,
            "native slots leaked after work completed"
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            6
        );
    }
}
