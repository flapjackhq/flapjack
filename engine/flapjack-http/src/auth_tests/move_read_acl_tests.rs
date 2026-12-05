//! The move read (`GET /1/indexes/{name}/operation`) takes the MOVE's own ACL:
//! a key that may not POST the move may not read it either. It is a read for
//! the release write fence, so it never waits for a mutation permit.
use super::*;
use crate::auth::route_acl::{route_policy, RouteAcl, RouteEffect};
use axum::http::Method;
use serde_json::{json, Value};

const APP_ID: &str = "app-id";
const ADMIN_KEY: &str = "admin-key";

fn key(acl: &str, indexes: &[&str]) -> ApiKey {
    ApiKey {
        acl: vec![acl.to_string()],
        indexes: indexes.iter().map(|index| index.to_string()).collect(),
        ..test_search_api_key(&format!("move read {acl} {indexes:?}"))
    }
}

async fn send(app: &Router, method: Method, uri: &str, api_key: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .header("x-algolia-application-id", APP_ID)
                .header("x-algolia-api-key", api_key)
                .body(Body::from(
                    json!({"operation":"move","destination":"products_new"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

#[test]
fn move_read_requires_the_move_acl_and_is_a_read() {
    let path = "/1/indexes/products/operation";
    assert_eq!(
        required_acl_for_route(&Method::GET, path),
        required_acl_for_route(&Method::POST, path)
    );
    assert_eq!(
        required_acl_for_route(&Method::GET, path),
        RouteAcl::Required("addObject")
    );
    assert_eq!(route_policy(&Method::GET, path).effect, RouteEffect::Read);
    assert_eq!(
        route_policy(&Method::POST, path).effect,
        RouteEffect::Mutation
    );
}

/// A customer key that cannot POST the move (search only, or write access to
/// another index) gets the same 403 for the read; a key that may move the
/// index reaches the read.
#[tokio::test]
async fn a_key_that_cannot_post_the_move_cannot_read_it() {
    let tmp = TempDir::new().unwrap();
    let key_store = Arc::new(KeyStore::load_or_create(tmp.path(), ADMIN_KEY));
    let (_, search_only) = key_store.create_key(key("search", &[]));
    let (_, other_index) = key_store.create_key(key("addObject", &["other"]));
    let (_, writer) = key_store.create_key(key("addObject", &["products"]));
    let app = crate::test_helpers::build_test_router(&tmp, Some(Arc::clone(&key_store)));
    let path = "/1/indexes/products/operation";
    let read = format!("{path}?requestId=read-acl");

    for refused in [&search_only, &other_index] {
        let posted = send(&app, Method::POST, path, refused).await;
        assert_eq!(posted.0, StatusCode::FORBIDDEN, "{}", posted.1);
        assert_eq!(send(&app, Method::GET, &read, refused).await, posted);
    }
    let (status, body) = send(&app, Method::GET, &read, &writer).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "move_request_unknown", "{body}");
}
