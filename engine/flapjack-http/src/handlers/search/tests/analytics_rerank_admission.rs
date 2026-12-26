use super::*;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reranked_search_falls_back_during_held_apply_and_recovers_afterwards() {
    let tmp = TempDir::new().unwrap();
    let prefix = "0123456789abcdef0123456789abcde0_";
    let index = format!("{prefix}products");
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let state = make_basic_search_state_with_analytics(
        &tmp,
        Some(Arc::new(AnalyticsQueryEngine::new(config.clone()))),
    );
    state
        .manager
        .set_analytics_collector(Arc::clone(&collector));
    state.manager.create_tenant(&index).unwrap();
    save_index_settings(
        &state,
        &index,
        &flapjack::index::settings::IndexSettings {
            dynamic_re_ranking: Some(true),
            ..Default::default()
        },
    );
    state
        .manager
        .add_documents_sync(
            &index,
            vec![
                make_brand_doc("zz_adidas-1", "running shoe", "Adidas"),
                make_brand_doc("nike-1", "running shoe", "Nike"),
            ],
        )
        .await
        .unwrap();
    let cutoff = chrono::Utc::now().timestamp_millis();
    record_click_events(&collector, "survivor", &index, "nike-1", 6, cutoff);
    let mut deleted = make_click_event("target", &index, "zz_adidas-1", cutoff);
    deleted.received_at_ms = Some(cutoff);
    collector.record_insight(deleted);
    collector.flush_all();
    let app = search_router(state);
    let body = json!({"query":"running shoe","enableReRanking":true});
    let warm = body_json(post_search(&app, &index, body.clone(), None).await).await;
    assert_eq!(
        warm["hits"][0]["objectID"], "nike-1",
        "fixture must have a real CTR ranking signal"
    );
    let reader = flapjack::analytics::hold_index_read_for_test(&config, &index)
        .await
        .unwrap();
    let command=serde_json::from_value(json!({"operation":"apply","customerPrefix":prefix,"deletion":{"userToken":"target","indexes":[index],"cutoffMs":cutoff}})).unwrap();
    let apply = tokio::spawn(
        crate::handlers::internal_user_deletion::user_token_deletion(
            axum::extract::State(crate::handlers::insights::GdprDeleteState {
                analytics_collector: Arc::clone(&collector),
                profile_store_base_path: tmp.path().to_path_buf(),
                gdpr_notifier: None,
            }),
            axum::Json(command),
        ),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while flapjack::analytics::operation_counts_for_test(&config, &index).1 == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Apply never reached its exclusive analytics admission");
    let response = tokio::time::timeout(
        Duration::from_millis(500),
        post_search(&app, &index, body.clone(), None),
    )
    .await;
    let still_held = !apply.is_finished();
    drop(reader);
    assert!(
        apply.await.unwrap().is_ok(),
        "Apply failed after its held reader was released"
    );
    assert!(
        still_held,
        "Apply must still own the mutation wait while search answers"
    );
    let response = response.expect("optional CTR lookup waited for Apply instead of falling back");
    assert_eq!(response.status(), StatusCode::OK);
    let fallback = body_json(response).await;
    assert_eq!(
        fallback["hits"][0]["objectID"], "zz_adidas-1",
        "busy analytics must retain the engine's baseline ranking"
    );
    let after = body_json(post_search(&app, &index, body, None).await).await;
    assert_eq!(
        after["hits"][0]["objectID"], "nike-1",
        "CTR ranking must recover with the surviving clicks after Apply"
    );
    let rows = AnalyticsQueryEngine::new(config)
        .query_events(
            &index,
            "SELECT user_token FROM events WHERE user_token = 'target'",
        )
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "Apply did not erase the held token's clicks"
    );
}
