//! Saves and searches go on while an erasure waits for a running analytics query.
use crate::test_helpers::{send_empty_request, send_json_request, TestStateBuilder};
use axum::http::{Method, StatusCode};
use flapjack::analytics::{
    hold_index_read_for_test, operation_counts_for_test, AnalyticsCollector, AnalyticsConfig,
};
use serde_json::json;
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

const BOUND: Duration = Duration::from_secs(10);
const PERSON: &str = "/1/usertokens/target";
const INDEX: &str = "/1/indexes/queried";

fn reached(ready: impl Fn() -> bool) -> bool {
    let end = Instant::now() + BOUND;
    while !ready() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

/// The query holds its analytics read and needs a runtime worker to finish.
/// The erasure waits for it. As many saves as workers, plus one, and a search
/// of another index must all be answered before the query may go on.
fn ordinary_work_goes_on(workers: usize, erasure: &'static str) {
    let root = tempfile::tempdir().unwrap();
    let config = AnalyticsConfig {
        enabled: true,
        data_dir: root.path().join("analytics"),
        flush_interval_secs: 3600,
        flush_size: 10_000,
        retention_days: 90,
    };
    let collector = AnalyticsCollector::new(config.clone());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .unwrap();
    let (state, app) = runtime.block_on(async {
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        state
            .manager
            .set_analytics_collector(Arc::clone(&collector));
        for index in ["docs", "queried"] {
            state.manager.create_tenant(index).unwrap();
        }
        let app = crate::router::build_router(
            Arc::clone(&state),
            None,
            Arc::clone(&collector),
            Arc::new(crate::middleware::TrustedProxyMatcher::from_optional_csv(None).unwrap()),
            root.path(),
            crate::router::RouterConfig {
                cors_mode: crate::startup::CorsMode::LoopbackOnly,
                disable_dashboard: true,
                replication_api_key: None,
                api_profile: crate::api_profile::ApiProfile::Full,
            },
        );
        (state, app)
    });
    collector.record_insight(
        serde_json::from_value(json!({
            "eventType": "view", "eventName": "Viewed", "index": "queried",
            "userToken": "target", "objectIDs": ["sku"]
        }))
        .unwrap(),
    );
    collector.flush_insights();

    let (started, running) = mpsc::channel();
    let (go_on, resume) = tokio::sync::oneshot::channel::<()>();
    let (finished, query) = mpsc::channel();
    let query_config = config.clone();
    runtime.spawn(async move {
        let reading = hold_index_read_for_test(&query_config, "queried")
            .await
            .unwrap();
        started.send(()).unwrap();
        resume.await.unwrap();
        drop(reading);
        let _ = finished.send(());
    });
    running.recv_timeout(BOUND).unwrap();

    let (erased, erasure_answer) = mpsc::channel();
    let eraser = app.clone();
    runtime.spawn(async move {
        let response = send_empty_request(&eraser, Method::DELETE, erasure).await;
        let _ = erased.send(response.status());
    });
    assert!(
        reached(|| operation_counts_for_test(&config, "queried").1 == 1),
        "the erasure never came to wait for the running query"
    );

    let (answered, answers) = mpsc::channel();
    let expected = workers + 2;
    for number in 0..expected {
        let (app, answered) = (app.clone(), answered.clone());
        runtime.spawn(async move {
            let response = if number <= workers {
                let uri = format!("/1/indexes/docs/{number}");
                send_json_request(&app, Method::PUT, &uri, json!({"title": "coat"})).await
            } else {
                let uri = "/1/indexes/docs/query";
                send_json_request(&app, Method::POST, uri, json!({"query": ""})).await
            };
            let _ = answered.send(response.status());
        });
    }
    let statuses: Vec<StatusCode> = (0..expected)
        .map_while(|_| answers.recv_timeout(BOUND).ok())
        .collect();
    let still_waiting = operation_counts_for_test(&config, "queried") == (1, 1, false);

    go_on.send(()).unwrap();
    let query_finished = query.recv_timeout(BOUND).is_ok();
    let erasure_finished = query_finished
        && erasure_answer.recv_timeout(BOUND) == Ok(StatusCode::OK)
        && reached(|| erasure != INDEX || !root.path().join("queried").exists());
    if erasure_finished {
        runtime.block_on(state.manager.graceful_shutdown());
    }
    // A stand-still leaves blocked workers behind; never wait for them here.
    runtime.shutdown_background();

    let answered = statuses.len();
    assert!(
        query_finished,
        "stand-still with {workers} workers during DELETE {erasure}: {answered} of {expected} \
         saves and searches were answered and the analytics query can no longer finish"
    );
    assert!(
        answered == expected && statuses.iter().all(StatusCode::is_success),
        "ordinary work waited for DELETE {erasure} with {workers} workers: {statuses:?}"
    );
    assert!(
        still_waiting,
        "the erasure did not wait for the query during the saves"
    );
    assert!(erasure_finished, "DELETE {erasure} never finished");
}

#[test]
fn one_worker_serves_saves_while_an_erasure_waits_for_a_query() {
    for erasure in [PERSON, INDEX] {
        ordinary_work_goes_on(1, erasure);
    }
}

#[test]
fn two_workers_serve_saves_while_an_erasure_waits_for_a_query() {
    for erasure in [PERSON, INDEX] {
        ordinary_work_goes_on(2, erasure);
    }
}
