mod analytics_stop {
    use super::*;
    use flapjack::analytics::{AnalyticsCollector, AnalyticsQueryEngine};
    use std::future::Future;
    use std::sync::mpsc;
    use std::task::Poll;

    async fn fixture(
        root: &tempfile::TempDir,
    ) -> (
        crate::server_init::InfrastructureState,
        Arc<crate::handlers::AppState>,
        crate::startup::ServerConfig,
    ) {
        let config =
            crate::server_init::server_bootstrap_tests::server_config_for_data_dir(root, None);
        let mut infra = super::super::initialize_server_infrastructure(
            &config,
            root.path(),
            None,
            config.node_config.clone(),
        )
        .await
        .unwrap();
        infra.analytics_config = flapjack::analytics::AnalyticsConfig::for_data_dir(root.path());
        infra.analytics_config.enabled = true;
        infra.analytics_collector = AnalyticsCollector::new(infra.analytics_config.clone());
        let state = crate::server_init::initialize_state(
            &infra,
            None,
            &config.data_dir,
            std::time::Instant::now(),
        )
        .unwrap();
        (infra, state, config)
    }

    fn event() -> flapjack::analytics::schema::InsightEvent {
        serde_json::from_value(serde_json::json!({
            "eventType":"view", "eventName":"accepted", "index":"docs",
            "userToken":"customer-1", "objectIDs":["a"]
        }))
        .unwrap()
    }

    fn deadline(seconds: u64) -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(seconds)
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn stalled_cold_inventory_obeys_the_stop_deadline() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        state.manager.create_tenant("cold").unwrap();
        state.manager.unload_tenant("cold");
        let async_thread = std::thread::current().id();
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        let _hook =
            state
                .manager
                .set_configuration_load_hook_for_test(Arc::new(move |index, phase| {
                    if index == "cold" && phase == "index-before-load-lock" {
                        assert_ne!(
                            std::thread::current().id(),
                            async_thread,
                            "inventory loading blocked the async thread"
                        );
                        if let Some(wait) = wait.lock().unwrap().take() {
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                    }
                }));
        let outcome = super::super::run_graceful_shutdown(&mut infra, &state, deadline(1)).await;
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        let manager = Arc::clone(&state.manager);
        tokio::task::spawn_blocking(move || manager.get_or_load("cold").unwrap())
            .await
            .unwrap();
        assert_eq!(
            outcome,
            ShutdownWaitOutcome::TimedOut,
            "stalled inventory escaped the stop deadline"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(start_paused = true)]
    async fn connection_drain_spends_the_cleanup_budget() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        let work = infra.analytics_collector.reserve_native_work().unwrap();
        let started = tokio::time::Instant::now();
        let stop_at = started + Duration::from_secs(1);
        let result = super::super::run_server_stop(
            async {
                tokio::time::sleep(Duration::from_millis(900)).await;
                Ok(())
            },
            std::future::ready(stop_at),
            &mut infra,
            &state,
            std::future::ready(Ok(())),
        )
        .await;
        drop(work);
        assert!(result.is_err(), "expired total stop reported success");
        assert_eq!(
            tokio::time::Instant::now() - started,
            Duration::from_secs(1),
            "connection drain granted cleanup a fresh deadline"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(start_paused = true)]
    async fn serving_stop_publishes_during_drain_and_again_for_the_last_request() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        let collector = Arc::clone(&infra.analytics_collector);
        collector.try_record_insights(vec![event()]).unwrap();
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        let (published, complete) = mpsc::channel();
        collector.set_insight_write_hook_for_test(Some(Arc::new(move |after| {
            if !after {
                if let Some(wait) = wait.lock().unwrap().take() {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            } else {
                published.send(()).unwrap();
            }
            Ok(())
        })));
        let start = tokio::time::Instant::now();
        let stop_at = start + Duration::from_secs(1);
        let last_request = Arc::clone(&collector);
        let serving = async move {
            tokio::time::sleep_until(start + Duration::from_millis(900)).await;
            let mut last = event();
            last.event_name = "last request".into();
            last_request.try_record_insights(vec![last]).unwrap();
            Ok(())
        };
        let mut stop = Box::pin(super::super::run_server_stop(
            serving,
            std::future::ready(stop_at),
            &mut infra,
            &state,
            std::future::ready(Ok(())),
        ));
        std::future::poll_fn(|cx| {
            assert!(stop.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("publication did not start while connections drained");
        tokio::time::advance(Duration::from_millis(200)).await;
        release.send(()).unwrap();
        complete
            .recv_timeout(Duration::from_secs(5))
            .expect("accepted event did not publish during connection drain");
        tokio::time::advance(Duration::from_millis(700)).await;
        // Native disk work has its modeled delay above; keep paused time fixed while it completes.
        let wall_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let result = loop {
            let result = std::future::poll_fn(|cx| {
                Poll::Ready(match stop.as_mut().poll(cx) {
                    Poll::Ready(result) => Some(result),
                    Poll::Pending => None,
                })
            })
            .await;
            if let Some(result) = result {
                break result;
            }
            assert!(
                std::time::Instant::now() < wall_deadline,
                "serving shutdown did not complete after native work settled"
            );
            tokio::task::yield_now().await;
        };
        drop(stop);
        result.expect("connection drain left no time to save accepted events");
        assert!(
            tokio::time::Instant::now() < stop_at,
            "serving cleanup granted itself a fresh deadline"
        );
        collector.set_insight_write_hook_for_test(None);
        assert_eq!(collector.pending_insight_events(), 0);
        let rows = AnalyticsQueryEngine::new(collector.config().clone())
            .query_events("docs", "SELECT event_name FROM events ORDER BY event_name")
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                serde_json::json!({"event_name":"accepted"}),
                serde_json::json!({"event_name":"last request"})
            ],
            "serving stop lost early or late accepted events"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn serving_stop_warns_on_completed_telemetry_export_failure() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        let result = super::super::run_server_stop(
            std::future::ready(Ok(())),
            std::future::ready(deadline(3)),
            &mut infra,
            &state,
            std::future::ready(Err(std::io::Error::other("telemetry export refused"))),
        )
        .await;
        assert!(
            result.is_ok(),
            "a refused telemetry export failed a drained service stop: {result:?}"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn production_stop_drains_detached_ingestion_before_publication() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        let collector = Arc::clone(&infra.analytics_collector);
        let reservation = collector.reserve_insights(vec![event()]).unwrap();
        let work = collector.reserve_native_work().unwrap();
        let (started, entered) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (done, completed) = mpsc::channel();
        let worker = tokio::spawn(work.run(move || {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            reservation.record().unwrap();
            done.send(()).unwrap();
        }));
        // Yield the runtime until the native closure really owns its work.
        tokio::task::yield_now().await;
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        let mut stop = Box::pin(super::super::run_graceful_shutdown(
            &mut infra,
            &state,
            deadline(3),
        ));
        std::future::poll_fn(|cx| {
            assert!(
                stop.as_mut().poll(cx).is_pending(),
                "production stop skipped its ingestion drain"
            );
            Poll::Ready(())
        })
        .await;
        assert!(
            collector.reserve_native_work().is_err(),
            "production drain did not close admission"
        );
        release.send(()).unwrap();
        let outcome = stop.await;
        completed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            outcome,
            ShutdownWaitOutcome::Drained,
            "detached ingestion was not drained before final publication"
        );
        let rows = AnalyticsQueryEngine::new(collector.config().clone())
            .query_events("docs", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "production stop lost detached admitted work");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn failed_final_flush_cannot_report_a_clean_stop() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        let collector = Arc::clone(&infra.analytics_collector);
        collector.try_record_insights(vec![event()]).unwrap();
        collector.set_insight_write_hook_for_test(Some(Arc::new(|_| Err("full disk".into()))));
        let outcome = super::super::run_graceful_shutdown(&mut infra, &state, deadline(3)).await;
        assert!(
            matches!(outcome, ShutdownWaitOutcome::Failed(_)),
            "failed final publication was reported as a clean stop"
        );
        collector.set_insight_write_hook_for_test(None);
        collector.flush_all();
        let rows = AnalyticsQueryEngine::new(collector.config().clone())
            .query_events("docs", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "accepted event did not survive the failed stop flush"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn production_stop_times_out_during_final_publication() {
        let _env = crate::test_helpers::ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir().unwrap();
        let (mut infra, state, _config) = fixture(&tmp).await;
        let collector = Arc::clone(&infra.analytics_collector);
        collector.try_record_insights(vec![event()]).unwrap();
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        let (done, completed) = mpsc::channel();
        collector.set_insight_write_hook_for_test(Some(Arc::new(move |after| {
            if !after {
                entered.send(()).unwrap();
                if let Some(wait) = wait.lock().unwrap().take() {
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            } else {
                done.send(()).unwrap();
            }
            Ok(())
        })));
        let outcome = super::super::run_graceful_shutdown(&mut infra, &state, deadline(1)).await;
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = release.send(());
        assert_eq!(
            outcome,
            ShutdownWaitOutcome::TimedOut,
            "final publication escaped the shutdown deadline"
        );
        completed.recv_timeout(Duration::from_secs(5)).unwrap();
        collector.set_insight_write_hook_for_test(None);
        assert!(super::super::require_drained_shutdown(outcome).is_err());
    }
}
