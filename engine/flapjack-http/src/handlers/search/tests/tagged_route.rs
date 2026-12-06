//! Test 1, HTTP rows: R12 personalisation, R13 CTR re-ranking with click
//! events, R26 browse keep today's path; the same requests without them are
//! ranked from tags.
use super::*;
use axum::routing::post;

fn routed_count(state: &AppState) -> u64 {
    state.manager.tag_budget.routed_searches()
}

fn hit_ids(body: &Value) -> Vec<String> {
    body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap().to_string())
        .collect()
}

async fn state_with_events(tmp: &TempDir) -> (Arc<AppState>, Arc<AnalyticsCollector>) {
    let analytics_cfg = test_analytics_config(tmp);
    let collector = AnalyticsCollector::new(analytics_cfg.clone());
    let engine = Arc::new(AnalyticsQueryEngine::new(analytics_cfg));
    (
        make_basic_search_state_with_analytics(tmp, Some(engine)),
        collector,
    )
}

async fn seed(state: &AppState, index: &str) {
    state.manager.create_tenant(index).unwrap();
    state
        .manager
        .add_documents_sync(
            index,
            vec![
                make_brand_doc("zz_adidas-1", "running shoe", "Adidas"),
                make_brand_doc("nike-1", "running shoe", "Nike"),
                make_brand_doc("puma-1", "running sock", "Puma"),
            ],
        )
        .await
        .unwrap();
}

/// R13: an index with a flushed click is not routed and keeps the CTR
/// order; an index without events is routed.
#[tokio::test]
async fn http_r13_click_events_keep_todays_path() {
    let tmp = TempDir::new().unwrap();
    let (state, collector) = state_with_events(&tmp).await;
    seed(&state, "fresh").await;
    seed(&state, "clicked").await;
    let now_ms = chrono::Utc::now().timestamp_millis();
    record_click_events(&collector, "u1", "clicked", "puma-1", 20, now_ms);
    collector.flush_all();
    let app = search_router(Arc::clone(&state));

    let before = routed_count(&state);
    let fresh =
        body_json(post_search(&app, "fresh", json!({"query": "running"}), None).await).await;
    assert_eq!(routed_count(&state), before + 1, "R13 base: routed");
    assert_eq!(fresh["nbHits"], 3);

    let before = routed_count(&state);
    let clicked =
        body_json(post_search(&app, "clicked", json!({"query": "running"}), None).await).await;
    assert_eq!(
        routed_count(&state),
        before,
        "R13: click events keep today's path"
    );
    let natural = body_json(
        post_search(
            &app,
            "clicked",
            json!({"query": "running", "enableReRanking": false}),
            None,
        )
        .await,
    )
    .await;
    // Re-ranking used today's scores: the clicked record moved up.
    assert_eq!(hit_ids(&clicked)[0], "puma-1", "{clicked}");
    assert_ne!(hit_ids(&clicked), hit_ids(&natural));
}

/// R12: personalisation reads today's score, so a personalised request is
/// not routed and keeps today's order; the same request without a user
/// token is routed. Re-ranking is off in both so R13 does not decide.
#[tokio::test]
async fn http_r12_personalisation_keeps_todays_path() {
    let tmp = TempDir::new().unwrap();
    let (state, collector) = state_with_events(&tmp).await;
    let index = "products_personalization".to_string();
    seed(&state, &index).await;
    let app = search_personalization_recommend_router(Arc::clone(&state));
    configure_nike_profile(&app, &collector, &index, "user-nike").await;
    let body = json!({"query": "running", "enablePersonalization": true, "enableReRanking": false});

    let before = routed_count(&state);
    let plain = body_json(post_search(&app, &index, body.clone(), None).await).await;
    assert_eq!(routed_count(&state), before + 1, "R12 base: routed");

    let before = routed_count(&state);
    let personal = body_json(post_search(&app, &index, body, Some("user-nike")).await).await;
    assert_eq!(
        routed_count(&state),
        before,
        "R12: personalisation keeps today's path"
    );
    assert_eq!(hit_ids(&personal)[0], "nike-1", "{personal}");
    assert_eq!(plain["nbHits"], personal["nbHits"]);
}

/// R26: browse walks today's order; the same word as a search is routed.
#[tokio::test]
async fn http_r26_browse_keeps_todays_path() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    seed(&state, "shoes").await;
    let app = Router::new()
        .route("/1/indexes/:indexName/query", post(search))
        .route(
            "/1/indexes/:indexName/browse",
            post(crate::handlers::browse::browse_index),
        )
        .with_state(Arc::clone(&state));

    let before = routed_count(&state);
    post_search(&app, "shoes", json!({"query": "running"}), None).await;
    assert_eq!(routed_count(&state), before + 1, "R26 base: routed");

    let before = routed_count(&state);
    let response =
        post_json_uri(&app, "/1/indexes/shoes/browse", json!({"query": "running"})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["nbHits"], 3);
    assert_eq!(
        routed_count(&state),
        before,
        "R26: browse keeps today's path"
    );
}

/// A routed hit's library score is 0.0 (D4). No hit field may come from it:
/// with `getRankingInfo`, each routed hit equals today's hit for the same
/// record field by field, `_rankingInfo` included. The clicked index keeps
/// today's path (R13); both indexes hold the same records.
#[tokio::test]
async fn http_routed_hits_with_ranking_info_equal_todays_hits() {
    let tmp = TempDir::new().unwrap();
    let (state, collector) = state_with_events(&tmp).await;
    seed(&state, "fresh").await;
    seed(&state, "clicked").await;
    let now_ms = chrono::Utc::now().timestamp_millis();
    record_click_events(&collector, "u1", "clicked", "puma-1", 20, now_ms);
    collector.flush_all();
    let app = search_router(Arc::clone(&state));
    let body = json!({"query": "running", "getRankingInfo": true});
    let by_id = |response: &Value| -> std::collections::BTreeMap<String, Value> {
        response["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (hit["objectID"].as_str().unwrap().to_string(), hit.clone()))
            .collect()
    };

    let before = routed_count(&state);
    let routed = body_json(post_search(&app, "fresh", body.clone(), None).await).await;
    assert_eq!(
        routed_count(&state),
        before + 1,
        "the fresh index is routed"
    );
    let before = routed_count(&state);
    let today = body_json(post_search(&app, "clicked", body, None).await).await;
    assert_eq!(
        routed_count(&state),
        before,
        "the clicked index keeps today's path"
    );

    let (routed, today) = (by_id(&routed), by_id(&today));
    assert_eq!(routed.len(), 3, "{routed:?}");
    assert!(routed.values().all(|hit| hit.get("_rankingInfo").is_some()));
    assert_eq!(routed, today);
}
