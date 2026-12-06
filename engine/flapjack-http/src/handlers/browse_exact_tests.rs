//! Browse and deleteByQuery are exact walks: they never read a search total,
//! read about one page of stored records per page, and keep their place
//! across commits and merges.
use super::*;
use crate::test_helpers::{body_json, send_json_request, TestStateBuilder};
use axum::http::{Method, StatusCode};
use axum::routing::post;
use axum::Router;
use flapjack::types::{Document, TaskStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use tempfile::TempDir;

const INDEX: &str = "exact";

fn app(state: &Arc<AppState>) -> Router {
    Router::new()
        .route("/1/indexes/:indexName/browse", post(browse_index))
        .route(
            "/1/indexes/:indexName/deleteByQuery",
            post(crate::handlers::objects::delete_by_query),
        )
        .with_state(Arc::clone(state))
}

fn record(n: usize) -> Document {
    let kind = if n.is_multiple_of(2) { "even" } else { "odd" };
    Document::from_json(&json!({"objectID": format!("r{n:05}"), "kind": kind, "n": n})).unwrap()
}

/// `count` records, committed in `commits` separate writes (one segment each).
async fn seeded(tmp: &TempDir, count: usize, commits: usize) -> Arc<AppState> {
    let state = TestStateBuilder::new(tmp).build_shared();
    state.manager.create_tenant(INDEX).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        attributes_for_faceting: vec!["kind".to_string()],
        ..Default::default()
    };
    settings
        .save(state.manager.base_path.join(INDEX).join("settings.json"))
        .unwrap();
    state.manager.invalidate_settings_cache(INDEX);
    let per_commit = count.div_ceil(commits);
    for start in (0..count).step_by(per_commit) {
        let docs = (start..count.min(start + per_commit)).map(record).collect();
        state.manager.add_documents_sync(INDEX, docs).await.unwrap();
    }
    state
}

async fn browse(app: &Router, body: Value) -> Value {
    let response = send_json_request(app, Method::POST, "/1/indexes/exact/browse", body).await;
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn ids(page: &Value) -> Vec<String> {
    page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap().to_string())
        .collect()
}

/// Every page of a browse, following cursors to the end, counting each id.
async fn browse_all(app: &Router, first: Value) -> (HashMap<String, usize>, Value) {
    let mut seen = HashMap::new();
    let mut page = browse(app, first).await;
    loop {
        for id in ids(&page) {
            *seen.entry(id).or_insert(0) += 1;
        }
        let Some(cursor) = page["cursor"].as_str().map(str::to_string) else {
            return (seen, page);
        };
        page = browse(app, json!({"cursor": cursor})).await;
    }
}

/// (a) An understated search total (what an estimating search may report)
/// must not end a browse early.
#[tokio::test]
async fn browse_returns_every_record_when_the_search_total_is_understated() {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 250, 1).await;
    let _understated = state.manager.understate_search_total_for_test(INDEX, 100);
    let app = app(&state);

    let (seen, first_page_total) = browse_all(&app, json!({"hitsPerPage": 50})).await;
    assert_eq!(seen.len(), 250, "every record must be browsed");
    assert!(seen.values().all(|&n| n == 1), "no record twice: {seen:?}");
    assert_eq!(first_page_total["nbHits"], 250);

    let (seen, _) = browse_all(&app, json!({"filters": "kind:even", "hitsPerPage": 40})).await;
    assert_eq!(seen.len(), 125, "every filtered record must be browsed");
}

/// (a) An understated search total must not make deleteByQuery delete too
/// few records: every match goes, every other record stays.
#[tokio::test]
async fn delete_by_query_deletes_every_match_when_the_search_total_is_understated() {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 3000, 1).await;
    let _understated = state.manager.understate_search_total_for_test(INDEX, 1000);

    let response = send_json_request(
        &app(&state),
        Method::POST,
        "/1/indexes/exact/deleteByQuery",
        json!({"filters": "kind:even"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = body_json(response).await["taskID"].as_i64().unwrap();
    for _ in 0..500 {
        if state
            .manager
            .get_task(&task.to_string())
            .is_ok_and(|task| task.status == TaskStatus::Succeeded)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let left: Vec<usize> = (0..3000)
        .filter(|&n| {
            let id = format!("r{n:05}");
            state.manager.get_document(INDEX, &id).unwrap().is_some()
        })
        .collect();
    assert!(
        left.iter().all(|n| n % 2 == 1),
        "{} matching records were left",
        left.iter().filter(|n| *n % 2 == 0).count()
    );
    assert_eq!(left.len(), 1500, "every non-matching record must stay");
}

/// (b) Page 50 of a 5,000-record browse reads about one page of stored
/// records, not the 50 pages before it.
#[tokio::test(flavor = "current_thread")]
async fn browse_page_fifty_reads_about_one_page_of_stored_records() {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 5000, 5).await;
    let app = app(&state);

    let mut page = browse(&app, json!({"hitsPerPage": 100})).await;
    for _ in 2..50 {
        let cursor = page["cursor"].as_str().unwrap().to_string();
        page = browse(&app, json!({"cursor": cursor})).await;
    }
    let cursor = page["cursor"].as_str().unwrap().to_string();
    let before = flapjack::query::executor::stored_records_read_on_this_thread();
    let last = browse(&app, json!({"cursor": cursor})).await;
    let read = flapjack::query::executor::stored_records_read_on_this_thread() - before;

    assert_eq!(ids(&last).len(), 100);
    assert!(
        last.get("cursor").is_none(),
        "page 50 is the last and leaves out cursor: {last}"
    );
    assert!(
        read <= 200,
        "page 50 read {read} stored records; one page is 100"
    );
}

fn doc(id: &str, kind: &str) -> Document {
    Document::from_json(&json!({"objectID": id, "kind": kind})).unwrap()
}

/// (c) Between two pages, records are deleted from those already returned,
/// added before and between them and after the cursor, committed and force
/// merged. A cursor that resumed at an offset would skip or repeat; this
/// one returns every record that existed for the whole browse exactly once.
async fn keeps_its_place_across_writes(filters: Option<&str>, hits_per_page: usize) {
    let tmp = TempDir::new().unwrap();
    let state = seeded(&tmp, 600, 3).await;
    let app = app(&state);
    let matches = |n: usize| filters.is_none() || n.is_multiple_of(2);

    let mut first_body = json!({"hitsPerPage": hits_per_page});
    if let Some(filters) = filters {
        first_body["filters"] = json!(filters);
    }
    let first = browse(&app, first_body).await;
    let mut seen: HashMap<String, usize> = HashMap::new();
    for id in ids(&first) {
        *seen.entry(id).or_insert(0) += 1;
    }
    let returned: Vec<String> = ids(&first);
    let deleted: Vec<String> = returned[..returned.len() / 2].to_vec();
    state
        .manager
        .delete_documents_sync(INDEX, deleted.clone())
        .await
        .unwrap();
    let added = (0..30)
        .map(|n| doc(&format!("a{n:03}"), "even"))
        .chain(returned.iter().map(|id| doc(&format!("{id}x"), "even")))
        .chain((600..650).map(record))
        .collect();
    state
        .manager
        .add_documents_sync(INDEX, added)
        .await
        .unwrap();
    state.manager.compact_index_sync(INDEX).await.unwrap();

    let cursor = first["cursor"].as_str().unwrap().to_string();
    let (rest, _) = browse_all(&app, json!({"cursor": cursor})).await;
    for (id, n) in rest {
        *seen.entry(id).or_insert(0) += n;
    }
    let repeated: Vec<_> = seen.iter().filter(|(_, &n)| n > 1).collect();
    assert!(repeated.is_empty(), "repeated: {repeated:?}");
    let skipped: Vec<_> = (0..600)
        .filter(|&n| matches(n))
        .map(|n| format!("r{n:05}"))
        .filter(|id| !deleted.contains(id) && !seen.contains_key(id))
        .collect();
    assert!(skipped.is_empty(), "skipped: {skipped:?}");
}

/// Pages of 20 out of 600 matches: each page walks the objectID dictionary.
#[tokio::test]
async fn browse_keeps_its_place_across_writes_before_between_and_after_it() {
    keeps_its_place_across_writes(None, 20).await;
}

/// Pages of 100 out of 300 matches: the walk runs out of budget (300 / 8
/// steps) and each page takes the rest from the matches themselves.
#[tokio::test]
async fn filtered_browse_keeps_its_place_across_writes_before_between_and_after_it() {
    keeps_its_place_across_writes(Some("kind:even"), 100).await;
}
