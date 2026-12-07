//! A customer search request through the handler carries its arrival time to
//! the engine: one that meets a segment whose rank arrays are being built
//! waits for that build, then is ranked on the fast route.
use super::*;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

/// Searches that waited for a rank build and then found its arrays.
fn waits_that_ended_built() -> u64 {
    flapjack::query::executor::gather_query_phase_metric_families()
        .into_iter()
        .filter(|family| family.get_name() == "flapjack_rank_wait_seconds")
        .flat_map(|family| family.get_metric().to_vec())
        .filter(|metric| metric.get_label().iter().any(|l| l.get_value() == "built"))
        .map(|metric| metric.get_histogram().get_sample_count())
        .sum()
}

fn record(id: &str, pop: u32) -> Document {
    Document::from_json(&json!({"objectID": id, "title": "anchor", "pop": pop})).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_request_waits_for_a_running_rank_build() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant("waits").unwrap();
    save_raw_settings_json(
        &state,
        "waits",
        &json!({"customRanking": ["desc(pop)"], "searchableAttributes": ["title"]}),
    );
    let records = (0..30).map(|i| record(&format!("r{i:02}"), i)).collect();
    state
        .manager
        .add_documents_sync("waits", records)
        .await
        .unwrap();
    // A commit's writer holds in its own segment's rank build, after the
    // reload that makes the segment visible to searches.
    let hold = state.manager.hold_rank_builds_for_test("waits");
    let writer = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let late = vec![record("late", 1000)];
            state.manager.add_documents_sync("waits", late).await
        })
    };
    assert!(
        hold.wait_reached(WAIT),
        "the commit never started its build"
    );
    let waits = waits_that_ended_built();
    let app = search_router(Arc::clone(&state));
    let search = tokio::spawn(async move {
        let body = json!({"query": "anchor", "hitsPerPage": 5});
        post_search(&app, "waits", body, None).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !search.is_finished(),
        "the request did not wait for the running build"
    );
    drop(hold);
    let response = tokio::time::timeout(WAIT, search).await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["hits"][0]["objectID"], "late");
    assert!(
        waits_that_ended_built() > waits,
        "the request was not ranked on the fast route after its wait"
    );
    writer.await.unwrap().unwrap();
}
