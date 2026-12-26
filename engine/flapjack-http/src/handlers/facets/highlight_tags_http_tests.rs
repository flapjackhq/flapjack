use super::*;
use crate::handlers::search::{batch_search, search};
use crate::test_helpers::{body_json, TestStateBuilder};
use axum::{body::Body, http::Request, routing::post, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

async fn send(app: &Router, path: &str, body: Value) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn stock_facet_highlight_tags_follow_hit_precedence_and_escaping_on_both_roads() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("tags").unwrap();
    let mut settings = IndexSettings {
        attributes_for_faceting: vec!["searchable(brand)".into()],
        searchable_attributes: Some(vec!["brand".into()]),
        ..Default::default()
    };
    let path = root.path().join("tags/settings.json");
    settings.save(&path).unwrap();
    let value = "shoe <b>&\" café";
    state
        .manager
        .add_documents_sync(
            "tags",
            vec![
                flapjack::types::Document::from_json(&json!({"objectID":"a","brand":value}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let app = Router::new()
        .route("/1/indexes/:indexName/query", post(search))
        .route("/1/indexes/:indexName/queries", post(batch_search))
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(search_facet_values),
        )
        .with_state(state.clone());
    for (saved, supplied, pre, end) in [
        (false, json!({}), "<em>", "</em>"),
        (
            false,
            json!({"highlightPreTag":"__ais-highlight__","highlightPostTag":"__/ais-highlight__"}),
            "__ais-highlight__",
            "__/ais-highlight__",
        ),
        (true, json!({}), "<mark>", "</mark>"),
        (
            true,
            json!({"highlightPreTag":"","highlightPostTag":""}),
            "",
            "",
        ),
        (true, json!({"highlightPreTag":"["}), "[", "</mark>"),
        (true, json!({"highlightPostTag":"]"}), "<mark>", "]"),
        (false, json!({"highlightPreTag":"["}), "[", "</em>"),
        (false, json!({"highlightPostTag":"]"}), "<em>", "]"),
    ] {
        settings.highlight_pre_tag = saved.then(|| "<mark>".into());
        settings.highlight_post_tag = saved.then(|| "</mark>".into());
        settings.save(&path).unwrap();
        state.manager.invalidate_settings_cache("tags");
        let mut hits = supplied.clone();
        hits["query"] = json!("shoe");
        hits["attributesToHighlight"] = json!(["brand"]);
        let hit = send(&app, "/1/indexes/tags/query", hits).await;
        let expected = format!("{pre}shoe{end} <b>&\" café");
        assert_eq!(
            hit["hits"][0]["_highlightResult"]["brand"]["value"],
            expected
        );
        for query in ["shoe", ""] {
            let mut body = supplied.clone();
            body["facetQuery"] = json!(query);
            let direct = send(&app, "/1/indexes/tags/facets/brand/query", body.clone()).await;
            body["indexName"] = json!("tags");
            body["type"] = json!("facet");
            body["facet"] = json!("brand");
            let batch = send(&app, "/1/indexes/*/queries", json!({"requests":[body]})).await;
            for result in [&direct, &batch["results"][0]] {
                assert_eq!(result["facetHits"][0]["value"], value);
                assert_eq!(
                    result["facetHits"][0]["highlighted"],
                    if query.is_empty() { value } else { &expected },
                    "wrong facet tags: saved={saved}, supplied={supplied}, query={query}"
                );
            }
        }
    }
    state.manager.graceful_shutdown().await;
}
