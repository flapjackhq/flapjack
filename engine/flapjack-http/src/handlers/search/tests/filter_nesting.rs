//! Excessive recursion must refuse the request instead of aborting a worker host.
use super::*;
use base64::Engine as _;

async fn nested_filter_request(forced: bool, filter: &str) -> axum::response::Response {
    let tmp = tempfile::Builder::new()
        .prefix("fj-filter-depth-http-")
        .tempdir()
        .unwrap();
    eprintln!("filter-depth fixture: {}", tmp.path().display());
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant("depth").unwrap();
    let app = search_router(state);
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/1/indexes/depth/query")
        .header("content-type", "application/json");
    let body = if forced {
        request = request.header(
            "x-flapjack-forced-filters",
            base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&[filter]).unwrap()),
        );
        json!({})
    } else {
        json!({"filters":filter})
    };
    app.oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn excessive_filter_nesting_body_returns_400_and_shallow_filter_still_works() {
    assert_eq!(
        nested_filter_request(false, "scope:private").await.status(),
        StatusCode::OK
    );
    let deep = format!("{}scope:private{}", "(".repeat(2000), ")".repeat(2000));
    assert!(deep.len() <= crate::dto::MAX_FILTER_BYTES);
    assert_eq!(
        nested_filter_request(false, &deep).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        nested_filter_request(false, "((scope:private))")
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn excessive_filter_nesting_forced_header_returns_400_and_shallow_filter_still_works() {
    let control = nested_filter_request(true, "scope:private").await;
    assert_eq!(control.status(), StatusCode::OK);
    assert_eq!(
        control.headers()["x-flapjack-restrictions-applied"],
        "forced-filters"
    );
    let deep = format!("{}scope:private{}", "(".repeat(2000), ")".repeat(2000));
    assert_eq!(
        nested_filter_request(true, &deep).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        nested_filter_request(true, "((scope:private))")
            .await
            .status(),
        StatusCode::OK
    );
}
