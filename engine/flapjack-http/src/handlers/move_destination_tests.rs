//! Destination rights are checked before any copy/move effect or accepted task.
use super::AppState;
use crate::auth::{generate_secured_api_key, ApiKey, KeyStore};
use crate::test_helpers::{build_test_router_for_state, TestStateBuilder};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tempfile::TempDir;
use tower::ServiceExt;

const ADMIN: &str = "move-fixture-admin";
struct Fixture {
    _root: TempDir,
    state: Arc<AppState>,
    app: Router,
    keys: Arc<KeyStore>,
}
impl Fixture {
    async fn new() -> Self {
        let root = TempDir::new().unwrap();
        let keys = Arc::new(KeyStore::load_or_create(root.path(), ADMIN));
        let mut state = TestStateBuilder::new(&root).with_analytics().build();
        state.key_store = Some(keys.clone());
        let state = Arc::new(state);
        let app =
            build_test_router_for_state(state.clone(), &root, Some(keys.clone()), root.path());
        let f = Self {
            _root: root,
            state,
            app,
            keys,
        };
        for name in ["a", "a_b"] {
            f.mutate(
                &format!("/1/indexes/{name}/settings"),
                "PUT",
                json!({"userData":{"owner":name}}),
                ADMIN,
            )
            .await;
            f.mutate(
                &format!("/1/indexes/{name}/kept"),
                "PUT",
                json!({"owner":name}),
                ADMIN,
            )
            .await;
        }
        f
    }
    fn key(&self, indexes: &[&str], secured: bool) -> String {
        let allowed = if secured {
            vec!["a", "a_b"]
        } else {
            indexes.to_vec()
        };
        let key: ApiKey = serde_json::from_value(json!({
            "hash":"", "salt":"", "createdAt":0,
            "acl":["search","addObject","editSettings","settings","analytics","usage","listIndexes"], "indexes":allowed
        }))
        .unwrap();
        let value = self.keys.create_key(key).1;
        if secured {
            generate_secured_api_key(&value, &format!("restrictIndices={}", indexes.join(",")))
        } else {
            value
        }
    }
    async fn call(&self, method: &str, path: &str, body: Value, key: &str) -> (StatusCode, Value) {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("x-algolia-application-id", "fixture")
                    .header("x-algolia-api-key", key)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn wait(&self, task: i64) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = self
                    .call("GET", &format!("/1/task/{task}"), Value::Null, ADMIN)
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                if body["status"] == "published" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn mutate(
        &self,
        path: &str,
        method: &str,
        body: Value,
        key: &str,
    ) -> (StatusCode, Value) {
        let (status, body) = self.call(method, path, body, key).await;
        if status.is_success() {
            if let Some(task) = body["taskID"].as_i64() {
                self.wait(task).await;
            } else if let Some(tasks) = body["taskID"].as_object() {
                for task in tasks.values() {
                    self.wait(task.as_i64().unwrap()).await;
                }
            }
        }
        (status, body)
    }
    async fn destination(&self) -> Value {
        let (status, record) = self
            .call("GET", "/1/indexes/a_b/kept", Value::Null, ADMIN)
            .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let (status, settings) = self
            .call("GET", "/1/indexes/a_b/settings", Value::Null, ADMIN)
            .await;
        assert_eq!(status, StatusCode::OK, "{settings}");
        json!({"record":record,"configuration":settings["userData"]})
    }
}

async fn refuses_destination(operation: &str, scope: Option<Vec<&str>>, secured: bool) {
    let f = Fixture::new().await;
    let key = f.key(&["a"], secured);
    assert_eq!(
        f.call("GET", "/1/indexes/a/kept", Value::Null, &key)
            .await
            .0,
        StatusCode::OK,
        "source access proves the key is valid"
    );
    let before = f.destination().await;
    let source_before = f.call("GET", "/1/indexes/a/kept", Value::Null, ADMIN).await;
    let mut request = json!({"operation":operation,"destination":"a_b"});
    if let Some(scope) = scope {
        request["scope"] = json!(scope);
    }
    let (status, body) = f
        .mutate("/1/indexes/a/operation", "POST", request, &key)
        .await;
    let after = f.destination().await;
    let source_after = f.call("GET", "/1/indexes/a/kept", Value::Null, ADMIN).await;
    f.state.manager.graceful_shutdown().await;
    assert_eq!(
        source_after, source_before,
        "the source must remain unchanged too"
    );
    assert_eq!(
        (status, body, after),
        (
            StatusCode::FORBIDDEN,
            json!({"message":"Invalid Application-ID or API key","status":403}),
            before
        )
    );
}
#[tokio::test]
async fn destination_rights_copy_parent() {
    refuses_destination("copy", None, false).await;
}
#[tokio::test]
async fn destination_rights_copy_secured() {
    refuses_destination("copy", None, true).await;
}
#[tokio::test]
async fn destination_rights_scoped_copy_parent() {
    refuses_destination("copy", Some(vec!["settings"]), false).await;
}
#[tokio::test]
async fn destination_rights_scoped_copy_secured() {
    refuses_destination("copy", Some(vec!["settings"]), true).await;
}
#[tokio::test]
async fn destination_rights_move_parent() {
    refuses_destination("move", None, false).await;
}
#[tokio::test]
async fn destination_rights_move_secured() {
    refuses_destination("move", None, true).await;
}
async fn completes_allowed_destination(secured: bool) {
    for operation in ["copy", "move"] {
        let f = Fixture::new().await;
        let key = f.key(&["a", "a_b"], secured);
        let (status, body) = f
            .mutate(
                "/1/indexes/a/operation",
                "POST",
                json!({"operation":operation,"destination":"a_b"}),
                &key,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            f.destination().await["record"],
            json!({"objectID":"kept","owner":"a"})
        );
        f.state.manager.graceful_shutdown().await;
    }
}

#[tokio::test]
async fn destination_rights_both_names_allowed_copy_and_move_complete() {
    completes_allowed_destination(false).await;
}
#[tokio::test]
async fn destination_rights_both_names_allowed_secured_copy_and_move_complete() {
    completes_allowed_destination(true).await;
}
