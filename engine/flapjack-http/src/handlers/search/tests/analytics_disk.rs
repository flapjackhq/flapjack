use super::*;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

#[test]
fn search_headers_cross_flush_boundaries_while_event_disk_is_held() {
    const CHILD: &str = "FJ_SEARCH_ANALYTICS_DISK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = format!(
            "{}::search_headers_cross_flush_boundaries_while_event_disk_is_held",
            module_path!().split_once("::").unwrap().1
        );
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let state = {
        let _runtime = runtime.enter();
        let state = make_basic_search_state(&tmp);
        state.manager.create_tenant("docs").unwrap();
        state
    };
    let mut config = test_analytics_config(&tmp);
    config.flush_size = 1;
    let collector = AnalyticsCollector::new(config.clone());
    flapjack::analytics::init_global_collector(Arc::clone(&collector));
    let (entered, held) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(Some(wait));
    collector.set_insight_write_hook_for_test(Some(Arc::new(move |after_publish| {
        if !after_publish {
            if let Some(wait) = wait.lock().unwrap().take() {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10))
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    })));
    let writer = Arc::clone(&collector);
    let (published, event_flush_completed) = mpsc::channel();
    let flush = std::thread::spawn(move || {
        writer.record_insight(
            serde_json::from_value(json!({
                "eventType":"view", "eventName":"held", "index":"docs",
                "userToken":"customer-1", "objectIDs":["a"]
            }))
            .unwrap(),
        );
        writer.flush_insights();
        published.send(()).unwrap();
    });
    held.recv_timeout(Duration::from_secs(5)).unwrap();
    let app = search_router(state);
    let (done, responses) = mpsc::channel();
    let searches = runtime.spawn(async move {
        let mut timings = Vec::new();
        for query in ["first", "second"] {
            let started = Instant::now();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/1/indexes/docs/query")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({"query":query,"clickAnalytics":true}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            timings.push((response.status(), started.elapsed()));
        }
        done.send(timings).unwrap();
    });
    let prompt = responses.recv_timeout(Duration::from_millis(500));
    let event_was_still_held = matches!(
        event_flush_completed.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    );
    release.send(()).unwrap();
    flush.join().unwrap();
    runtime.block_on(searches).unwrap();
    let timings = prompt.expect("search headers waited for analytics disk work");
    assert!(
        event_was_still_held,
        "event flush ended before both search headers were observed"
    );
    for (status, elapsed) in timings {
        assert_eq!(status, StatusCode::OK);
        assert!(
            elapsed < Duration::from_millis(500),
            "headers took {elapsed:?}"
        );
    }
    collector.flush_all();
    let engine = AnalyticsQueryEngine::new(config);
    let rows = runtime
        .block_on(engine.query_searches("docs", "SELECT query FROM searches"))
        .unwrap();
    let events = runtime
        .block_on(engine.query_events("docs", "SELECT event_name FROM events"))
        .unwrap();
    assert_eq!(events.len(), 1, "the held event must publish after release");
    assert_eq!(
        rows.len(),
        2,
        "both searches must enqueue analytics across their flush boundary"
    );
}
